//! Post-commit metadata application for the disk commit thread.
//!
//! Applies permissions, ownership, timestamps, ACLs, and xattrs to the
//! committed file, mirroring upstream `set_file_attrs()` in receiver.c.
//! Metadata is applied to the temp file before rename to match upstream
//! `rsync.c:finish_transfer()` line 974: "Change permissions before putting
//! the file into place."

use std::path::{Path, PathBuf};

use crate::disk_commit::LiveAclCache;
use metadata::AclIdMapper;

use crate::delta_apply::ChecksumVerifier;
use crate::full_fname::{FullFnamePaths, full_fname_path};
use crate::pipeline::messages::{BeginMessage, ComputedChecksum};

use super::super::config::DiskCommitConfig;

/// Applies metadata, ACLs, and xattrs to the given path.
///
/// Called with the temp file path before rename (upstream
/// `rsync.c:finish_transfer()` line 974), or with the final destination
/// path for inplace writes and after cross-device copy fallback.
///
/// Skips metadata for device targets: changing perms/ownership on a device
/// node after writing data is not appropriate.
///
/// `ok_to_set_time` is upstream's `finish_transfer()` argument of that name,
/// the file's `recv_ok`: an in-place file that failed verification keeps the
/// mtime its writes gave it rather than the sender's, so a later quick check
/// does not take the damaged file for an up-to-date one.
///
/// upstream: rsync.c:974-974, :1021-1021 - `ok_to_set_time ? ATTRS_ACCURATE_TIME
/// : ATTRS_SKIP_MTIME | ATTRS_SKIP_ATIME | ATTRS_SKIP_CRTIME`
pub(super) fn apply_file_metadata(
    target_path: &Path,
    begin: &BeginMessage,
    config: &DiskCommitConfig,
    ok_to_set_time: bool,
) -> Option<(PathBuf, String)> {
    // The desired metadata rides on the begin message per-file (see
    // `BeginMessage::file_entry`), so the disk thread no longer indexes a shared
    // clone of the whole receiver flist.
    let file_entry = begin.file_entry.as_ref();

    if begin.is_device_target {
        None
    } else if let Some(refused) = refused_operator_temp(target_path, config) {
        Some(refused)
    } else {
        // upstream: receiver.c:1299-1350 - dest_mode()'s `stat_mode`/`exists`
        // inputs come from the basis the receiver opened, captured before any
        // write (see `BeginMessage::dest_mode_basis`).
        let pre_transfer_meta = begin.dest_mode_basis.clone();
        apply_metadata_acls_and_xattrs(
            target_path,
            MetadataApplyInputs {
                file_entry,
                metadata_opts: config.metadata_opts.as_ref(),
                acl_cache: config.acl_cache.as_ref(),
                acl_id_map: config.acl_id_map.as_deref(),
                xattr_list: begin.xattr_list.as_ref(),
                xattr_filter: config.xattr_filter.as_deref(),
                am_root: config.am_root,
                pre_transfer_meta,
                // upstream: xattrs.c:1222 rsync_xal_set(fname, ..., fnamecmp) -
                // an abbreviated entry the generator left unrequested resolves
                // against the basis (fnamecmp) actually used. `xattr_basis`
                // carries the --fuzzy / --link-dest / --compare-dest /
                // --partial-dir basis when it differs from the destination;
                // absent that (fnamecmp == fname), the pre-transfer destination
                // still holds the referenced value, so fall back to file_path.
                basis_path: begin.xattr_basis.as_deref().unwrap_or(&begin.file_path),
                dest_root: config.dest_dir.as_deref(),
                fname_paths: config.full_fname_paths(),
                attrs_flags: if ok_to_set_time {
                    metadata::AttrsFlags::empty()
                } else {
                    metadata::AttrsFlags::SKIP_MTIME
                        | metadata::AttrsFlags::SKIP_ATIME
                        | metadata::AttrsFlags::SKIP_CRTIME
                },
            },
        )
    }
}

/// The `stat %s failed` error of a temp outside the destination (an absolute
/// `--temp-dir`) whose directory the ownership walk refuses, or which is gone.
///
/// No attribute is set then: `--keep-dirlinks`, ACLs and xattrs reach such a
/// path by name, so they would follow the refused symlink.
///
/// The line is printed here, ahead of the rename that the same walk refuses
/// next: a refused rename returns only its own error to the session.
///
/// upstream: rsync.c:537-544 set_file_attrs() - link_stat(), then return 0
#[cfg(unix)]
pub(super) fn refused_operator_temp(
    path: &Path,
    config: &DiskCommitConfig,
) -> Option<(PathBuf, String)> {
    let dest_dir = config.dest_dir.as_deref()?;
    if path.starts_with(dest_dir) {
        return None;
    }
    let error = super::commit::lstat_operator_temp(path).err()?;
    let text = format!(
        "stat {} failed: {}",
        full_fname_path(path, config.full_fname_paths()),
        logging::upstream_errno_text(&error)
    );
    super::commit::report_commit_step(format!("rsync: [receiver] {text}"));
    Some((path.to_path_buf(), text))
}

/// Non-Unix targets have no symlink ownership to judge.
#[cfg(not(unix))]
pub(super) fn refused_operator_temp(
    _path: &Path,
    _config: &DiskCommitConfig,
) -> Option<(PathBuf, String)> {
    None
}

/// Cohesive inputs for [`apply_metadata_acls_and_xattrs`], sourced from the
/// receiver's caches and the begin message. Grouped into one struct so the
/// apply entry point stays within a sensible argument count.
struct MetadataApplyInputs<'a> {
    /// Flist entry describing the desired metadata, if resolvable.
    file_entry: Option<&'a protocol::flist::FileEntry>,
    /// Permission/ownership/timestamp options.
    metadata_opts: Option<&'a metadata::MetadataOptions>,
    /// Cached ACLs to apply after permissions.
    acl_cache: Option<&'a LiveAclCache>,
    /// Cross-host id remapper for named ACL entries.
    acl_id_map: Option<&'a AclIdMapper>,
    /// Received xattr list, applied before the ACL.
    xattr_list: Option<&'a protocol::xattr::XattrList>,
    /// `x`-modifier xattr name filter.
    xattr_filter: Option<&'a filters::FilterSet>,
    /// Upstream's `am_root`, deciding which xattr names are stored.
    am_root: protocol::AmRoot,
    /// Pre-transfer destination stat feeding `dest_mode()`.
    pre_transfer_meta: Option<fast_io::EntryMetadata>,
    /// fnamecmp basis file for abbreviated xattr resolution.
    basis_path: &'a Path,
    /// Destination tree the xattr writes are pinned beneath.
    dest_root: Option<&'a Path>,
    /// Path context a failed step's name renders against.
    fname_paths: FullFnamePaths<'a>,
    /// Time attributes `set_file_attrs()` leaves alone.
    attrs_flags: metadata::AttrsFlags,
}

/// Applies file metadata, ACLs, and xattrs from the receiver's caches.
///
/// Combines `apply_metadata_from_file_entry` with `apply_acls_from_cache` and
/// `apply_xattrs_from_list` into a single call that mirrors upstream
/// `set_file_attrs()` in receiver.c. ACLs are applied after permissions so that
/// any ACL mask is set on the final mode. The xattr list is applied before the
/// ACL, as upstream does, so a `--fake-super` ACL stash survives it.
///
/// Returns `Some((path, error_message))` on failure, `None` on success or when
/// no metadata/entry is available.
fn apply_metadata_acls_and_xattrs(
    file_path: &Path,
    inputs: MetadataApplyInputs<'_>,
) -> Option<(PathBuf, String)> {
    let MetadataApplyInputs {
        file_entry,
        metadata_opts,
        acl_cache,
        acl_id_map,
        xattr_list,
        xattr_filter,
        am_root,
        pre_transfer_meta,
        basis_path,
        dest_root,
        fname_paths,
        attrs_flags,
    } = inputs;

    let (opts, entry) = match (metadata_opts, file_entry) {
        (Some(o), Some(e)) => (o, e),
        _ => return None,
    };

    // Skip the cached post-rename stat: the file was just committed from a
    // temp file, so its on-disk metadata will not match the desired entry.
    // Pass the PRE-transfer stat instead so `set_file_attrs()`'s dest_mode()
    // chmod keeps an existing file's prior perm bits and applies the
    // umask-masked source mode to a brand-new file.
    if let Err(e) = metadata::apply_metadata_with_attrs_flags_and_pre_transfer(
        file_path,
        entry,
        opts,
        None,
        attrs_flags,
        pre_transfer_meta,
    ) {
        // upstream: rsync.c:697-699, 812, 845-847 - set_file_attrs() reports
        // the failed step in rsyserr() wording, naming the file it was handed
        // (the temp file before the rename) through full_fname().
        let fname = full_fname_path(e.path(), fname_paths);
        let text = e
            .set_file_attrs_text(&fname)
            .unwrap_or_else(|| e.to_string());
        return Some((file_path.to_path_buf(), text));
    }

    // upstream: rsync.c:740 set_xattr() runs before set_acl_fdat()
    // (rsync.c:829). rsync_xal_set() removes every name missing from the
    // list except %stat (xattrs.c:1114), so under --fake-super an ACL
    // stash written first would be removed here. rsync.c:740 ignores
    // set_xattr()'s result, so a failed list still reaches the ACL step and
    // the first failure is reported afterwards.
    let mut first_error = None;
    if let Some(xattr_list) = xattr_list {
        let filter = xattr_filter.map(|set| {
            move |name: &str| set.xattr_name_allowed(name, filters::XattrSide::Receiver)
        });
        let filter_ref = filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool);
        // upstream: rsync_xal_set(fname, ..., fnamecmp) resolves an abbreviated
        // value against the basis file - the pre-transfer destination, which
        // still holds its old attributes while we stage the temp file.
        if let Err(e) = crate::receiver::apply_xattr_list(
            file_path,
            xattr_list,
            true,
            Some(basis_path),
            filter_ref,
            // upstream: rsync.c:585-600 - a confined receiver re-pins the leaf
            // and refuses rather than falling back to a path-based lsetxattr.
            dest_root,
            am_root,
        ) {
            first_error = Some((file_path.to_path_buf(), e.to_string()));
        }
    }

    // upstream: set_file_attrs() calls set_acl() after perms/times/ownership
    if let Some(cache) = acl_cache
        && let Some(access_ndx) = entry.acl_ndx()
    {
        let cache = &*cache.read().expect("ACL cache lock poisoned");
        let follow = !entry.is_symlink();
        // upstream: acls.c:1183 - under `--fake-super`, set_rsync_acl()
        // stashes the ACL in an xattr instead of calling sys_acl_set_file(),
        // since an unprivileged account cannot reliably apply an arbitrary
        // ACL (particularly named user/group entries).
        let result = if opts.fake_super_enabled() {
            metadata::store_acls_via_fake_super(
                file_path,
                cache,
                access_ndx,
                entry.def_acl_ndx(),
                follow,
                entry.mode(),
            )
        } else {
            metadata::apply_acls_from_cache(
                file_path,
                cache,
                access_ndx,
                entry.def_acl_ndx(),
                follow,
                Some(entry.mode()),
                acl_id_map,
                // upstream: rsync.c:585-600,828 - the ACL rides the same
                // confined leaf pin as the xattrs above.
                dest_root,
            )
        };
        if let Err(e) = result {
            first_error.get_or_insert_with(|| (file_path.to_path_buf(), e.to_string()));
        }
    }

    first_error
}

/// Finalizes a checksum verifier into a `ComputedChecksum`.
pub(super) fn finalize_checksum(verifier: ChecksumVerifier) -> ComputedChecksum {
    let mut buf = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let len = verifier.finalize_into(&mut buf);
    ComputedChecksum { bytes: buf, len }
}

#[cfg(test)]
mod tests {
    use super::apply_file_metadata;
    use crate::disk_commit::DiskCommitConfig;
    use crate::pipeline::messages::BeginMessage;

    fn begin_for(
        path: &std::path::Path,
        entry: Option<protocol::flist::FileEntry>,
    ) -> BeginMessage {
        BeginMessage {
            file_path: path.to_path_buf(),
            target_size: 0,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: false,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: entry,
            log_name: None,
        }
    }

    /// The disk thread must source a file's metadata from the entry carried on
    /// its begin message, not from a shared receiver flist (which this crate no
    /// longer clones for the disk thread). Proven by handing `apply_file_metadata`
    /// a config with an empty flist context and an entry only on the message:
    /// the permission and mtime it applies must be the message entry's, which
    /// only holds if the message channel is the source of truth.
    #[cfg(unix)]
    #[test]
    fn metadata_is_sourced_from_begin_message_entry() {
        use std::os::unix::fs::PermissionsExt;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("from_message.dat");
        std::fs::write(&path, b"payload").unwrap();
        // Seed a mode that differs from the entry's so a pass-through (no apply)
        // or a wrong source would be visible.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut entry = protocol::flist::FileEntry::new_file(
            std::path::PathBuf::from("from_message.dat"),
            7,
            0o640,
        );
        entry.set_mtime(1_600_000_000, 0);

        let config = DiskCommitConfig {
            metadata_opts: Some(
                metadata::MetadataOptions::new()
                    .preserve_permissions(true)
                    .preserve_times(true),
            ),
            ..DiskCommitConfig::default()
        };

        // target_path == file_path: the final-destination apply path.
        let begin = begin_for(&path, Some(entry));
        let err = apply_file_metadata(&path, &begin, &config, true);
        assert!(err.is_none(), "metadata apply reported an error: {err:?}");

        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o640,
            "permissions must come from the begin-message entry"
        );
        let mtime = test_support::file_times::mtime_of(&meta).unix_seconds();
        assert_eq!(
            mtime, 1_600_000_000,
            "mtime must come from the begin-message entry"
        );
    }

    /// Applies an entry of `entry_mode` to a staged 0o600 temp file whose
    /// receiver-captured basis has `basis_mode` (`None`: no basis), with
    /// `--perms` set to `perms`, and returns the staged file's mode.
    #[cfg(unix)]
    fn staged_mode(basis_mode: Option<u32>, entry_mode: u32, perms: bool) -> u32 {
        use std::os::unix::fs::PermissionsExt;

        // Pin the umask; metadata caches it on first read and nextest runs
        // each test in its own process.
        let prev = rustix::process::umask(rustix::fs::Mode::from_bits_truncate(0o022));

        let dir = test_support::create_tempdir();
        let final_path = dir.path().join("dest.dat");
        let staged = dir.path().join("staged.tmp");
        std::fs::write(&staged, b"payload").unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).unwrap();
        let dest_mode_basis = basis_mode.map(|mode| {
            let basis = dir.path().join("basis.dat");
            std::fs::write(&basis, b"basis").unwrap();
            std::fs::set_permissions(&basis, std::fs::Permissions::from_mode(mode)).unwrap();
            fast_io::EntryMetadata::from(std::fs::metadata(&basis).unwrap())
        });

        let entry = protocol::flist::FileEntry::new_file(
            std::path::PathBuf::from("dest.dat"),
            7,
            entry_mode,
        );
        let config = DiskCommitConfig {
            metadata_opts: Some(
                metadata::MetadataOptions::new()
                    .preserve_permissions(perms)
                    .preserve_times(false),
            ),
            ..DiskCommitConfig::default()
        };
        let mut begin = begin_for(&final_path, Some(entry));
        begin.dest_mode_basis = dest_mode_basis;
        let err = apply_file_metadata(&staged, &begin, &config, true);
        let got = std::fs::metadata(&staged).unwrap().permissions().mode() & 0o7777;
        rustix::process::umask(prev);

        assert!(err.is_none(), "metadata apply reported an error: {err:?}");
        got
    }

    // WHY: without --perms upstream's dest_mode() keeps the opened basis's
    // own bits (rsync.c:475-485, exists == 1). The basis can be a
    // --partial-dir, --fuzzy or alt-dest file, so the commit must use the
    // stat the receiver captured, not re-stat the final path.
    #[cfg(unix)]
    #[test]
    fn without_perms_the_basis_bits_are_kept() {
        assert_eq!(staged_mode(Some(0o600), 0o666, false), 0o600);
    }

    // WHY: with no basis upstream's dest_mode() takes the new-file arm,
    // `flist_mode & (~CHMOD_BITS | dflt_perms)`: 0o666 & 0o755 = 0o644.
    #[cfg(unix)]
    #[test]
    fn without_perms_no_basis_takes_the_new_file_mode() {
        assert_eq!(staged_mode(None, 0o666, false), 0o644);
    }

    // WHY: with --perms upstream never calls dest_mode() (receiver.c:1338),
    // so the entry mode lands whatever basis was opened.
    #[cfg(unix)]
    #[test]
    fn with_perms_the_entry_mode_replaces_the_basis_bits() {
        assert_eq!(staged_mode(Some(0o640), 0o604, true), 0o604);
    }

    /// With no entry on the message (and no shared flist), the apply path is a
    /// no-op rather than a panic or an index into a list that no longer exists.
    /// This pins the `None` contract that replaced the old
    /// `file_list.get(index)` miss.
    #[test]
    fn absent_entry_applies_no_metadata() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("no_entry.dat");
        std::fs::write(&path, b"payload").unwrap();

        let config = DiskCommitConfig {
            metadata_opts: Some(metadata::MetadataOptions::new().preserve_permissions(true)),
            ..DiskCommitConfig::default()
        };
        let begin = begin_for(&path, None);
        assert!(apply_file_metadata(&path, &begin, &config, true).is_none());
    }

    /// ACL case: the access/default ACL indices live in the entry's `extras`
    /// box, which the receiver's `reclaim_heap_data` zeroes when it frees a
    /// completed flist segment. Carrying the entry on the begin message means
    /// the disk thread reads those indices from its own per-file copy, immune to
    /// that reclaim - so the ACL apply branch (`entry.acl_ndx()` /
    /// `entry.def_acl_ndx()` in `apply_metadata_acls_and_xattrs`) sees the right
    /// values. This pins the delivery of the ACL indices via the message; the OS
    /// ACL application itself is covered by the daemon ACL integration tests.
    #[test]
    fn acl_indices_ride_on_the_begin_message_entry() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("acl.dat");
        std::fs::write(&path, b"payload").unwrap();

        let mut entry =
            protocol::flist::FileEntry::new_file(std::path::PathBuf::from("acl.dat"), 7, 0o640);
        entry.set_acl_ndx(3);
        entry.set_def_acl_ndx(4);

        let begin = begin_for(&path, Some(entry));
        let carried = begin.file_entry.as_ref().expect("entry present on message");
        assert_eq!(
            carried.acl_ndx(),
            Some(3),
            "access ACL index must survive on the begin-message entry"
        );
        assert_eq!(
            carried.def_acl_ndx(),
            Some(4),
            "default ACL index must survive on the begin-message entry"
        );

        // With no ACL cache configured the apply path skips ACLs cleanly (the
        // `if let Some(cache)` guard), so carrying acl indices never regresses a
        // plain metadata apply.
        let config = DiskCommitConfig {
            metadata_opts: Some(metadata::MetadataOptions::new().preserve_permissions(true)),
            ..DiskCommitConfig::default()
        };
        assert!(apply_file_metadata(&path, &begin, &config, true).is_none());
    }

    /// Runs the commit-path apply for `root/sub/victim`, where `sub` is a
    /// symlink out of the tree to `outside/`, and reports whether the ACL
    /// landed on `outside/victim`. `confine` selects whether the commit
    /// config carries the destination root, as the receiver's does.
    #[cfg(all(target_os = "linux", feature = "acl"))]
    fn acl_reaches_outside_through_swapped_parent(confine: bool) -> bool {
        use protocol::acl::{IdAccess, RsyncAcl};

        let tmp = test_support::create_tempdir();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let victim = outside.join("victim");
        std::fs::write(&victim, b"outside").unwrap();
        let swapped = root.join("sub");
        std::os::unix::fs::symlink(&outside, &swapped).unwrap();
        assert!(
            std::fs::symlink_metadata(&swapped)
                .unwrap()
                .file_type()
                .is_symlink(),
            "fixture must plant the escaping parent symlink"
        );

        // A named-user entry, so the kernel stores a real ACL xattr instead
        // of folding the entries into the mode bits.
        let mut acl = RsyncAcl::from_mode(0o640);
        acl.names.push(IdAccess::user(54_321, 0x04));
        let mut cache = protocol::acl::AclCache::new();
        let ndx = cache.store_access(acl);
        let mut entry =
            protocol::flist::FileEntry::new_file(std::path::PathBuf::from("sub/victim"), 7, 0o640);
        entry.set_acl_ndx(ndx);

        let path = swapped.join("victim");
        let config = DiskCommitConfig {
            // ACLs alone: the timestamp apply is path-based and would fail
            // first on the swapped parent, hiding the ACL arm under test.
            metadata_opts: Some(
                metadata::MetadataOptions::new()
                    .preserve_times(false)
                    .preserve_permissions(false),
            ),
            acl_cache: Some(std::sync::Arc::new(std::sync::RwLock::new(cache))),
            dest_dir: confine.then(|| root.clone()),
            ..DiskCommitConfig::default()
        };
        let _ = apply_file_metadata(&path, &begin_for(&path, Some(entry)), &config, true);
        matches!(xattr::get(&victim, "system.posix_acl_access"), Ok(Some(_)))
    }

    /// CVE-2026-53799: the receiver's commit path must hand its destination
    /// root to the ACL apply, so a parent raced into a symlink cannot carry
    /// the received ACL outside the tree. The unconfined run is the control:
    /// it proves this fixture really redirects a path-based apply, so the
    /// confined run's clean victim is the pin refusing, not a no-op.
    /// upstream: rsync.c:585-600,828 - `xattr_refuse` skips set_acl_fdat().
    #[cfg(all(target_os = "linux", feature = "acl"))]
    #[test]
    fn commit_path_acl_apply_is_pinned_beneath_the_destination_root() {
        if !acl_reaches_outside_through_swapped_parent(false) {
            eprintln!("skipping: the temp filesystem does not store POSIX ACLs");
            return;
        }
        assert!(
            !acl_reaches_outside_through_swapped_parent(true),
            "the commit path applied the ACL outside the destination root through a swapped parent"
        );
    }

    /// #9094: a `--fake-super` receiver stores the ACL in `user.rsync.%aacl`,
    /// a name the sender's xattr list never carries. Applying the list removes
    /// every unlisted name but `%stat` (upstream xattrs.c:1114), so upstream
    /// applies it first (rsync.c:740) and the ACL after (rsync.c:829). In the
    /// other order the commit deletes the stash it just wrote and the file's
    /// ACL is lost.
    #[cfg(all(target_os = "linux", feature = "acl"))]
    #[test]
    fn fake_super_acl_stash_survives_the_xattr_list() {
        use protocol::acl::{IdAccess, RsyncAcl};
        use protocol::xattr::{XattrEntry, XattrList};

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f");
        std::fs::write(&path, b"payload").unwrap();
        if xattr::set(&path, "user.probe", b"1").is_err() {
            eprintln!("skipping: the temp filesystem does not store user xattrs");
            return;
        }
        xattr::remove(&path, "user.probe").unwrap();

        let mut acl = RsyncAcl::from_mode(0o640);
        acl.names.push(IdAccess::user(54_321, 0x04));
        let mut cache = protocol::acl::AclCache::new();
        let ndx = cache.store_access(acl);
        let mut entry =
            protocol::flist::FileEntry::new_file(std::path::PathBuf::from("f"), 7, 0o640);
        entry.set_acl_ndx(ndx);

        let config = DiskCommitConfig {
            metadata_opts: Some(
                metadata::MetadataOptions::new()
                    .preserve_times(false)
                    .preserve_permissions(false)
                    .fake_super(true),
            ),
            acl_cache: Some(std::sync::Arc::new(std::sync::RwLock::new(cache))),
            ..DiskCommitConfig::default()
        };
        let mut begin = begin_for(&path, Some(entry));
        begin.xattr_list = Some(XattrList::with_entries(vec![XattrEntry::new(
            b"user.foo".to_vec(),
            b"bar".to_vec(),
        )]));
        let err = apply_file_metadata(&path, &begin, &config, true);
        assert!(err.is_none(), "metadata apply reported an error: {err:?}");
        assert_eq!(
            xattr::get(&path, "user.foo").unwrap().as_deref(),
            Some(&b"bar"[..]),
            "the sender's xattr must land"
        );
        assert!(
            xattr::get(&path, "user.rsync.%aacl").unwrap().is_some(),
            "the --fake-super ACL stash must survive the xattr list"
        );
    }

    /// rsync.c:740 ignores set_xattr()'s result, so a list the kernel refuses
    /// still leaves the ACL step to run: the file keeps its ACL and the xattr
    /// failure is what the commit reports.
    #[cfg(all(target_os = "linux", feature = "acl"))]
    #[test]
    fn refused_xattr_list_still_applies_the_acl() {
        use protocol::acl::{IdAccess, RsyncAcl};
        use protocol::xattr::{XattrEntry, XattrList};

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f");
        std::fs::write(&path, b"payload").unwrap();
        if xattr::set(&path, "user.probe", b"1").is_err() {
            eprintln!("skipping: the temp filesystem does not store user xattrs");
            return;
        }
        xattr::remove(&path, "user.probe").unwrap();

        let mut acl = RsyncAcl::from_mode(0o640);
        acl.names.push(IdAccess::user(54_321, 0x04));
        let mut cache = protocol::acl::AclCache::new();
        let ndx = cache.store_access(acl);
        let mut entry =
            protocol::flist::FileEntry::new_file(std::path::PathBuf::from("f"), 7, 0o640);
        entry.set_acl_ndx(ndx);

        let config = DiskCommitConfig {
            metadata_opts: Some(
                metadata::MetadataOptions::new()
                    .preserve_times(false)
                    .preserve_permissions(false)
                    .fake_super(true),
            ),
            acl_cache: Some(std::sync::Arc::new(std::sync::RwLock::new(cache))),
            ..DiskCommitConfig::default()
        };
        let mut begin = begin_for(&path, Some(entry));
        // XATTR_NAME_MAX is 255: the kernel refuses this name with ERANGE.
        let mut refused = b"user.".to_vec();
        refused.resize(300, b'n');
        begin.xattr_list = Some(XattrList::with_entries(vec![XattrEntry::new(
            refused,
            b"v".to_vec(),
        )]));
        let err = apply_file_metadata(&path, &begin, &config, true);
        assert!(err.is_some(), "the refused xattr must be reported");
        assert!(
            xattr::get(&path, "user.rsync.%aacl").unwrap().is_some(),
            "a failed xattr list must not skip the ACL step"
        );
    }
}
