use std::fs;
use std::time::SystemTime;

use ::metadata::{MetadataOptions, ModifyWindow};

use crate::local_copy::executor::system_time_within_window;

use super::{LocalCopyChangeSet, TimeChange};

impl LocalCopyChangeSet {
    /// Computes a change set for a file-like entry (regular files and symlinks).
    ///
    /// The position-2 `c` glyph is reserved for `--checksum` mode (upstream:
    /// `generator.c:2875` - `if (always_checksum > 0) iflags |=
    /// ITEM_REPORT_CHANGE`); this constructor leaves it cleared. Callers
    /// running under `--checksum` should use
    /// [`for_file_with_checksum`](Self::for_file_with_checksum) and pass
    /// `checksum_enabled = true`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_file(
        metadata: &impl StatFields,
        existing: Option<&fast_io::EntryMetadata>,
        metadata_options: &MetadataOptions,
        destination_previously_existed: bool,
        wrote_data: bool,
        xattrs_changed: bool,
        acls_enabled: bool,
        modify_window: ModifyWindow,
    ) -> Self {
        Self::for_file_with_checksum(
            metadata,
            existing,
            metadata_options,
            destination_previously_existed,
            wrote_data,
            xattrs_changed,
            acls_enabled,
            false,
            modify_window,
        )
    }

    /// Computes a change set, gating the `c` (checksum) glyph on `checksum_enabled`.
    ///
    /// upstream: generator.c:2875 - `if (always_checksum > 0) iflags |=
    /// ITEM_REPORT_CHANGE`. The position-2 `c` glyph fires only under
    /// `--checksum`; without it, even when the receiver wrote new data, the
    /// itemize line keeps `.` in slot 2. Callers that have an explicit
    /// `--checksum` flag should use this constructor and pass `true` only
    /// when checksum-mode is active.
    ///
    /// `xattrs_changed` is the *result* of the xattr comparison, not the `-X`
    /// flag: upstream `generator.c:654-660` sets `ITEM_REPORT_XATTR` only when
    /// `xattr_diff()` finds the destination's attributes differ from the
    /// sender's. Compute it with
    /// `xattrs_differ_from_source`
    /// before anything writes the source attributes onto the destination.
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    pub(crate) fn for_file_with_checksum(
        metadata: &impl StatFields,
        existing: Option<&fast_io::EntryMetadata>,
        metadata_options: &MetadataOptions,
        destination_previously_existed: bool,
        wrote_data: bool,
        xattrs_changed: bool,
        acls_enabled: bool,
        checksum_enabled: bool,
        modify_window: ModifyWindow,
    ) -> Self {
        let mut change_set = Self::new();

        if wrote_data && checksum_enabled {
            change_set = change_set.with_checksum_changed(true);
        }

        if !destination_previously_existed {
            change_set = change_set.with_size_changed(true);
        } else if let Some(existing_metadata) = existing
            && metadata.size() != existing_metadata.len()
        {
            change_set = change_set.with_size_changed(true);
        }

        change_set = change_set.with_time_change(determine_time_change(
            metadata_options,
            metadata,
            existing,
            destination_previously_existed,
            wrote_data,
            modify_window,
        ));

        // Symlinks join the perm compare only where oc can actually chmod a
        // link (`metadata::CAN_CHMOD_SYMLINK` = macOS/BSD), so report and
        // action never drift: a reported `p` is always backed by the matching
        // apply in metadata::apply_symlink_permissions_like. Upstream skips the
        // compare only where `CAN_CHMOD_SYMLINK` is undefined (rsync.h:500-501,
        // HAVE_LCHMOD or HAVE_SETATTRLIST, probed at configure.ac:942,950); the
        // `#ifndef` block at generator.c:631-635 then compiles out. On Linux
        // the const is false and a link's `st_mode` is a fixed 0777, so nothing
        // is reported or applied. Mirrors the receiver itemize guard.
        let is_symlink = metadata.is_symlink();
        let symlink_perms_ok = !is_symlink || ::metadata::CAN_CHMOD_SYMLINK;

        // upstream: generator.c:620-622 - itemize() sets ITEM_REPORT_ATIME when
        // `atimes_ndx` (`-U`) is active for a non-dir, non-symlink whose access
        // time differs from the destination. same_time() is called with a zero
        // nanosecond component for both sides (F_ATIME(file) and st_atime), so
        // this is a whole-second comparison honouring `--modify-window`. The
        // `for_file` constructor only ever handles regular files and symlinks,
        // so `!is_symlink` matches upstream's `!S_ISLNK` guard; a fresh
        // destination is instead covered by the ITEM_IS_NEW `+` fill.
        #[cfg(unix)]
        if !is_symlink
            && metadata_options.atimes()
            && destination_previously_existed
            && let Some(existing_metadata) = existing
            && !modify_window.same_time(
                metadata_access_secs(metadata),
                0,
                metadata_access_secs(existing_metadata),
                0,
            )
        {
            change_set = change_set.with_access_time_changed(true);
        }

        if symlink_perms_ok
            && metadata_options.permissions()
            && permissions_changed(metadata, existing, destination_previously_existed)
        {
            change_set = change_set.with_permissions_changed(true);
        }

        // A `--chmod` spec never reaches a symlink's mode: upstream gates every
        // `tweak_mode()` call on `!S_ISLNK` (flist.c:2039-2040 send_file_name,
        // flist.c:1244-1245 recv_file_entry, rsync.c:823-824 the daemon
        // `outgoing chmod`), so a link's mode arrives at itemize() untweaked and
        // the `p` column stays driven by the plain `-p` / `-E` compare
        // (generator.c:502-511 `perms_differ`). Reporting `p` here would be a
        // report with no apply behind it, since
        // metadata::apply_symlink_permissions_like ignores `--chmod` for the
        // same reason.
        if !is_symlink && metadata_options.chmod().is_some() {
            change_set = change_set.with_permissions_changed(true);
        }

        if owner_changed(
            metadata_options,
            metadata,
            existing,
            destination_previously_existed,
        ) {
            change_set = change_set.with_owner_changed(true);
        }

        if group_changed(
            metadata_options,
            metadata,
            existing,
            destination_previously_existed,
        ) {
            change_set = change_set.with_group_changed(true);
        }

        if metadata_options.user_mapping().is_some() {
            change_set = change_set.with_owner_changed(true);
        }

        if metadata_options.group_mapping().is_some() {
            change_set = change_set.with_group_changed(true);
        }

        if xattrs_changed {
            change_set = change_set.with_xattr_changed(true);
        }

        if acls_enabled {
            change_set = change_set.with_acl_changed(true);
        }

        change_set
    }

    /// Computes a change set for an existing destination directory.
    ///
    /// Mirrors upstream `itemize()` (`generator.c:595-668`) for the directory
    /// branch reached via `generator.c:2305-2308` when `statret == 0`: the
    /// receiver flags `ITEM_REPORT_TIME` when `mtime_differs` (gated by
    /// `!omit_dir_times`), `ITEM_REPORT_PERMS` when the masked mode bits
    /// differ, and `ITEM_REPORT_OWNER`/`ITEM_REPORT_GROUP` when ownership
    /// differs. ACL/xattr drift is signalled when those features are active.
    /// Symlink-only flags and size are skipped because directories never
    /// participate in those positions.
    pub fn for_existing_directory(
        source: &fs::Metadata,
        existing: &fast_io::EntryMetadata,
        metadata_options: &MetadataOptions,
        omit_dir_times: bool,
        xattrs_changed: bool,
        acls_enabled: bool,
        modify_window: ModifyWindow,
    ) -> Self {
        let mut change_set = Self::new();

        let times_preserved = metadata_options.times() && !omit_dir_times;
        if times_preserved {
            let new_mtime = metadata_modified_time(source);
            let old_mtime = metadata_modified_time(existing);
            // upstream: generator.c:616 - itemize() sets ITEM_REPORT_TIME via
            // `!same_time(file->modtime, 0, &sxp->st)`. same_time() (util1.c:1867)
            // compares whole seconds under `--modify-window`, so a sub-second
            // mtime drift on a directory must NOT light the `t` glyph. This is
            // type-agnostic in upstream: directories use the same same_time()
            // path as files.
            match (new_mtime, old_mtime) {
                (Some(new_value), Some(old_value))
                    if system_time_within_window(new_value, old_value, modify_window) => {}
                _ => {
                    change_set = change_set.with_time_change(Some(TimeChange::Modified));
                }
            }
        }

        if metadata_options.permissions() && permissions_changed(source, Some(existing), true) {
            change_set = change_set.with_permissions_changed(true);
        }
        if metadata_options.chmod().is_some() {
            change_set = change_set.with_permissions_changed(true);
        }

        if owner_changed(metadata_options, source, Some(existing), true) {
            change_set = change_set.with_owner_changed(true);
        }
        if group_changed(metadata_options, source, Some(existing), true) {
            change_set = change_set.with_group_changed(true);
        }

        if metadata_options.user_mapping().is_some() {
            change_set = change_set.with_owner_changed(true);
        }
        if metadata_options.group_mapping().is_some() {
            change_set = change_set.with_group_changed(true);
        }

        if xattrs_changed {
            change_set = change_set.with_xattr_changed(true);
        }
        if acls_enabled {
            change_set = change_set.with_acl_changed(true);
        }

        change_set
    }

    /// Computes a change set for a recreated symlink whose existing
    /// destination already pointed somewhere different.
    ///
    /// Mirrors upstream `generator.c:2451-2452`, where the recreate path calls
    /// `itemize(... ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE ...)`.
    /// `ITEM_REPORT_CHANGE` lights up the `c` glyph in position 2 to signal
    /// that the link target itself changed. `itemize()` then adds
    /// `ITEM_REPORT_TIME` when `keep_time` holds and the symlink's mtime
    /// differs from the existing link's mtime; without `keep_time` (no `-t`,
    /// or `-J`) the `ITEM_LOCAL_CHANGE` branch at generator.c:615-619 sets it
    /// unconditionally.
    ///
    /// The mtime comparison uses `same_time()` semantics via
    /// `system_time_within_window`, not exact equality: upstream `itemize()` at
    /// `generator.c:622-623` calls `mtime_differs()` ->
    /// `same_time(stp->st_mtime, ..., file->modtime, ...)` (util1.c:1867), which
    /// with the default `modify_window == 0` compares WHOLE SECONDS only
    /// (`f1_sec == f2_sec`) and ignores the fractional part. Two links whose
    /// mtimes fall in the same wall-clock second but differ in nanoseconds
    /// therefore do NOT light the `t` glyph upstream; an exact `SystemTime`
    /// comparison would spuriously report `ITEM_REPORT_TIME` (rendering
    /// `cLc.t......` instead of `cLc........`).
    pub fn for_recreated_symlink(
        source: &fs::Metadata,
        existing: &fast_io::EntryMetadata,
        metadata_options: &MetadataOptions,
        omit_link_times: bool,
        modify_window: ModifyWindow,
    ) -> Self {
        let mut change_set = Self::new().with_checksum_changed(true);

        let times_preserved = metadata_options.times() && !omit_link_times;
        if times_preserved {
            let new_mtime = metadata_modified_time(source);
            let old_mtime = metadata_modified_time(existing);
            match (new_mtime, old_mtime) {
                (Some(new_value), Some(old_value))
                    if system_time_within_window(new_value, old_value, modify_window) => {}
                _ => {
                    change_set = change_set.with_time_change(Some(TimeChange::Modified));
                }
            }
        } else {
            // upstream: generator.c:615-619 - without `keep_time` the
            // ITEM_LOCAL_CHANGE branch sets ITEM_REPORT_TIME unconditionally
            // for a recreated link. log.c:1026-1029 renders it `t` when mtimes
            // are preserved (`-J` only drops keep_time, not preserve_mtimes)
            // and `T` when they are not.
            let change = if metadata_options.times() {
                TimeChange::Modified
            } else {
                TimeChange::TransferTime
            };
            change_set = change_set.with_time_change(Some(change));
        }

        // No perm/owner/group slots are lit for a recreated symlink: oc does
        // not currently apply a symlink's mode (nothing calls lchmod or
        // setattrlist), so it must not report a change it will not make.
        // Upstream is not the reason - it chmods every file type
        // (rsync.c:837-851, no S_ISLNK gate) and handles symlink portability
        // inside do_chmod (syscall.c:2125), which tries lchmod then
        // setattrlist(FSOPT_NOFOLLOW). Revisit with symlink-mode support.
        change_set
    }

    /// Computes a change set for a device or special file whose existing
    /// destination is being recreated because it differs from the source.
    ///
    /// Mirrors upstream `generator.c:2535-2540`: after `atomic_create()`
    /// recreates the node, `itemize()` runs with
    /// `ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE` and `statret == 0`.
    /// `ITEM_REPORT_CHANGE` lights the position-2 `c` glyph; its source is the
    /// `st_rdev` mismatch (for devices) or the `_S_IFMT` mismatch (for
    /// specials) that made `quick_check_ok()` return false at
    /// `generator.c:746-760`, so the caller passes that comparison in via
    /// `content_differs`. `itemize()` (`generator.c:595-668`) then derives the
    /// remaining glyphs exactly as for a regular file: `ITEM_REPORT_TIME`
    /// (rendered `t` when preserving mtimes and they differ, `T` when mtimes
    /// are not preserved because `ITEM_LOCAL_CHANGE` marks a fresh recreate),
    /// `ITEM_REPORT_PERMS`, and owner/group. Size is never reported because
    /// `S_ISREG` is false for device and special nodes (`generator.c:605`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_recreated_device(
        source: &impl StatFields,
        existing: &fast_io::EntryMetadata,
        metadata_options: &MetadataOptions,
        modify_window: ModifyWindow,
        content_differs: bool,
        xattrs_changed: bool,
        acls_enabled: bool,
    ) -> Self {
        let mut change_set = Self::new();

        // upstream: generator.c:2538-2539 - the recreate path passes
        // ITEM_REPORT_CHANGE, but it is only reached because quick_check_ok()
        // found a differing device number / special type. Light the `c` glyph
        // from that same comparison.
        if content_differs {
            change_set = change_set.with_checksum_changed(true);
        }

        // upstream: generator.c:615-619 - with preserve_mtimes (`keep_time`),
        // ITEM_REPORT_TIME fires only when the mtime differs (rendered `t`).
        // Without preserve_mtimes, the ITEM_LOCAL_CHANGE branch sets
        // ITEM_REPORT_TIME unconditionally for a freshly recreated node
        // (rendered `T` via log.c:1028-1029). When the node is not being
        // recreated (`content_differs == false`, i.e. the upstream identical
        // branch that passes iflags 0) the time is reported only under
        // preserve_mtimes when it differs.
        if metadata_options.times() {
            let new_mtime = metadata_modified_time(source);
            let old_mtime = metadata_modified_time(existing);
            match (new_mtime, old_mtime) {
                (Some(new_value), Some(old_value))
                    if system_time_within_window(new_value, old_value, modify_window) => {}
                _ => change_set = change_set.with_time_change(Some(TimeChange::Modified)),
            }
        } else if content_differs {
            change_set = change_set.with_time_change(Some(TimeChange::TransferTime));
        }

        // upstream: generator.c:636-641 - perms compared via BITS_EQUAL under
        // preserve_perms; an explicit --chmod always reports.
        if metadata_options.permissions() && permissions_changed(source, Some(existing), true) {
            change_set = change_set.with_permissions_changed(true);
        }
        if metadata_options.chmod().is_some() {
            change_set = change_set.with_permissions_changed(true);
        }

        // upstream: generator.c:642-645 - owner/group flags.
        if owner_changed(metadata_options, source, Some(existing), true) {
            change_set = change_set.with_owner_changed(true);
        }
        if group_changed(metadata_options, source, Some(existing), true) {
            change_set = change_set.with_group_changed(true);
        }
        if metadata_options.user_mapping().is_some() {
            change_set = change_set.with_owner_changed(true);
        }
        if metadata_options.group_mapping().is_some() {
            change_set = change_set.with_group_changed(true);
        }

        if xattrs_changed {
            change_set = change_set.with_xattr_changed(true);
        }
        if acls_enabled {
            change_set = change_set.with_acl_changed(true);
        }

        change_set
    }
}

/// Determines the appropriate time-change variant based on metadata options
/// and the relationship between new and existing file metadata.
fn determine_time_change(
    metadata_options: &MetadataOptions,
    metadata: &impl StatFields,
    existing: Option<&fast_io::EntryMetadata>,
    destination_previously_existed: bool,
    wrote_data: bool,
    modify_window: ModifyWindow,
) -> Option<TimeChange> {
    if metadata_options.times() {
        if !destination_previously_existed {
            return Some(TimeChange::Modified);
        }

        let new_mtime = metadata_modified_time(metadata);
        let old_mtime = existing.and_then(metadata_modified_time);

        // upstream: generator.c:616 - the ITEM_REPORT_TIME bit is set via
        // `!same_time(file->modtime, 0, &sxp->st)`. same_time() (util1.c:1867)
        // treats two mtimes as equal when their whole-second delta is within
        // `--modify-window`, so a sub-window drift must NOT light the `t` glyph.
        match (new_mtime, old_mtime) {
            (Some(new_value), Some(old_value))
                if system_time_within_window(new_value, old_value, modify_window) =>
            {
                None
            }
            _ => Some(TimeChange::Modified),
        }
    } else if wrote_data || !destination_previously_existed {
        Some(TimeChange::TransferTime)
    } else {
        None
    }
}

/// Returns `true` when the permission bits differ between the new and existing metadata.
fn permissions_changed(
    metadata: &impl StatFields,
    existing: Option<&fast_io::EntryMetadata>,
    destination_previously_existed: bool,
) -> bool {
    let new_mode = metadata_mode(metadata);
    if !destination_previously_existed {
        return new_mode.is_some();
    }

    match (new_mode, existing.and_then(metadata_mode)) {
        (Some(new_value), Some(old_value)) => new_value != old_value,
        (Some(_), None) => true,
        (None, Some(_)) => true,
        _ => false,
    }
}

/// Returns `true` when the owner (uid) differs or an override is in effect.
fn owner_changed(
    metadata_options: &MetadataOptions,
    metadata: &impl StatFields,
    existing: Option<&fast_io::EntryMetadata>,
    destination_previously_existed: bool,
) -> bool {
    if let Some(override_uid) = metadata_options.owner_override() {
        return existing.and_then(metadata_uid) != Some(override_uid);
    }

    if !metadata_options.owner() {
        return false;
    }

    let new_uid = metadata_uid(metadata);
    if !destination_previously_existed {
        return new_uid.is_some();
    }

    match (new_uid, existing.and_then(metadata_uid)) {
        (Some(new_value), Some(old_value)) => new_value != old_value,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Returns `true` when the group (gid) differs or an override is in effect.
fn group_changed(
    metadata_options: &MetadataOptions,
    metadata: &impl StatFields,
    existing: Option<&fast_io::EntryMetadata>,
    destination_previously_existed: bool,
) -> bool {
    if let Some(override_gid) = metadata_options.group_override() {
        return existing.and_then(metadata_gid) != Some(override_gid);
    }

    if !metadata_options.group() {
        return false;
    }

    let new_gid = metadata_gid(metadata);
    if !destination_previously_existed {
        return new_gid.is_some();
    }

    match (new_gid, existing.and_then(metadata_gid)) {
        (Some(new_value), Some(old_value)) => new_value != old_value,
        (Some(_), None) => true,
        _ => false,
    }
}

/// The stat fields change detection compares, read the same way off the
/// source's `std::fs::Metadata`, the destination's anchored stat and either
/// one folded through its `--fake-super` record.
pub(crate) trait StatFields {
    fn size(&self) -> u64;
    fn is_symlink(&self) -> bool;
    fn modified_time(&self) -> Option<SystemTime>;
    #[cfg(unix)]
    fn access_secs(&self) -> i64;
    #[cfg(unix)]
    fn mode_bits(&self) -> u32;
    #[cfg(unix)]
    fn owner(&self) -> u32;
    #[cfg(unix)]
    fn group(&self) -> u32;
}
impl StatFields for fs::Metadata {
    fn size(&self) -> u64 {
        self.len()
    }
    fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }
    fn modified_time(&self) -> Option<SystemTime> {
        self.modified().ok()
    }
    #[cfg(unix)]
    fn access_secs(&self) -> i64 {
        std::os::unix::fs::MetadataExt::atime(self)
    }
    #[cfg(unix)]
    fn mode_bits(&self) -> u32 {
        std::os::unix::fs::MetadataExt::mode(self)
    }
    #[cfg(unix)]
    fn owner(&self) -> u32 {
        std::os::unix::fs::MetadataExt::uid(self)
    }
    #[cfg(unix)]
    fn group(&self) -> u32 {
        std::os::unix::fs::MetadataExt::gid(self)
    }
}
impl StatFields for fast_io::EntryMetadata {
    fn size(&self) -> u64 {
        self.len()
    }
    fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }
    fn modified_time(&self) -> Option<SystemTime> {
        self.modified().ok()
    }
    #[cfg(unix)]
    fn access_secs(&self) -> i64 {
        self.atime()
    }
    #[cfg(unix)]
    fn mode_bits(&self) -> u32 {
        self.mode()
    }
    #[cfg(unix)]
    fn owner(&self) -> u32 {
        self.uid()
    }
    #[cfg(unix)]
    fn group(&self) -> u32 {
        self.gid()
    }
}
/// Extracts the modification time from filesystem metadata.
fn metadata_modified_time(metadata: &impl StatFields) -> Option<SystemTime> {
    metadata.modified_time()
}
/// Extracts the whole-second access time from filesystem metadata.
///
/// upstream: generator.c:621 compares `st_atime` via `same_time(..., 0, ..., 0)`
/// - a zero nanosecond component on both sides - so only whole seconds matter.
#[cfg(unix)]
fn metadata_access_secs(metadata: &impl StatFields) -> i64 {
    metadata.access_secs()
}
/// Extracts the Unix permission mode from filesystem metadata.
#[cfg(unix)]
fn metadata_mode(metadata: &impl StatFields) -> Option<u32> {
    Some(metadata.mode_bits())
}
/// Returns `None` on non-Unix platforms where permission modes are unavailable.
#[cfg(not(unix))]
fn metadata_mode(_metadata: &impl StatFields) -> Option<u32> {
    None
}
/// Extracts the owner uid from filesystem metadata.
#[cfg(unix)]
fn metadata_uid(metadata: &impl StatFields) -> Option<u32> {
    Some(metadata.owner())
}
/// Returns `None` on non-Unix platforms where uid is unavailable.
#[cfg(not(unix))]
fn metadata_uid(_metadata: &impl StatFields) -> Option<u32> {
    None
}
/// Extracts the group gid from filesystem metadata.
#[cfg(unix)]
fn metadata_gid(metadata: &impl StatFields) -> Option<u32> {
    Some(metadata.group())
}
/// Returns `None` on non-Unix platforms where gid is unavailable.
#[cfg(not(unix))]
fn metadata_gid(_metadata: &impl StatFields) -> Option<u32> {
    None
}
