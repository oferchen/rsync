//! Ownership resolution and chown operations.
//!
//! Handles UID/GID resolution with overrides, mappings, and numeric-id rules,
//! plus path-based and fd-based chown application. Includes fake-super support
//! for non-root ownership preservation via extended attributes.

use crate::error::MetadataError;
use crate::options::MetadataOptions;
use std::fs;
use std::path::Path;

#[cfg(unix)]
use crate::id_lookup::{lookup_group_by_name, lookup_user_by_name, map_gid, map_uid};
#[cfg(unix)]
use protocol::idlist::{trace_set_gid, trace_set_uid};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::BorrowedFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// Applies a path-based `chown`/`lchown`, anchoring on the parent dirfd to
/// defeat ancestor-symlink-swap TOCTOU attacks.
///
/// Resolves the parent through [`super::confined_parent`] (symlinks that leave
/// the destination root refused, the operator's own path trusted) and anchors
/// `fchownat` on that dirfd: a symlink swapped into a receiver-created ancestor
/// directory would otherwise be followed, redirecting the chown outside the
/// module. Mirrors the chmod-symlink-race cutover in
/// [`super::permissions::set_permissions_like`]. Under `--insecure-links` the
/// path is resolved as it is written.
///
/// `follow_symlinks` is about the last name, and true only for the destination
/// root (see [`super::ParentWalk::names_root`]). Any other name is a symlink only
/// for a symlink entry, or for a directory entry that `--keep-dirlinks` left
/// behind one, whose target keeps its owner.
///
/// Both branches perform the ownership change through the libc
/// `chown`/`lchown`/`fchownat` symbol rather than a raw syscall. This is
/// mandatory for `fakeroot` compatibility: fakeroot interposes the libc
/// symbols via `LD_PRELOAD` and fakes the change for a non-root process; a
/// raw syscall bypasses libc, so fakeroot never sees the call and the kernel
/// returns `EPERM`, dropping every file to `0:0`. Only the parent-directory
/// walk uses `openat2`, which fakeroot ignores because it tracks ownership per
/// inode on the chown call, not on directory opens.
/// upstream: syscall.c:do_lchown() calls the lchown(2) libc symbol (chown(2)
/// without `HAVE_LCHOWN`) and do_lchown_at() calls fchownat(2); rsync 3.4.3+
/// resolves them under the module dirfd (CVE-2026-29518).
///
/// `parent_dirfd` optionally carries the destination's parent directory,
/// already resolved through the SAME `secure_open_dir` walk `secure_chown_at`
/// performs internally (see [`crate::apply::ParentDirFd`]). When present - the
/// receiver applies several attributes to one file - the chown anchors on the
/// shared dirfd instead of re-walking the parent, which is byte-identical
/// confinement. It is only ever `Some` on the non-`ParentWalk::Follow` path,
/// so the `--insecure-links` branch is unaffected. Without it the parent
/// is resolved by [`super::confined_parent`], which trusts the operator's
/// destination root and confines only the names below it.
#[cfg(unix)]
fn chown_path(
    path: &Path,
    owner: Option<u32>,
    group: Option<u32>,
    follow_symlinks: bool,
    parent_walk: super::ParentWalk<'_>,
    parent_dirfd: super::ParentDirFd<'_>,
) -> Result<(), MetadataError> {
    if parent_walk.follows() {
        return fast_io::libc_calls::chown_path(path, owner, group, follow_symlinks)
            .map_err(|error| MetadataError::new(crate::error::CHOWN_CONTEXT, path, error));
    }

    // `u32::MAX` is `fchownat`'s `(uid_t)-1` / `(gid_t)-1` "leave unchanged"
    // sentinel, matching `owner`/`group` of `None`.
    let uid = owner.unwrap_or(u32::MAX);
    let gid = group.unwrap_or(u32::MAX);
    super::at_confined_parent(
        path,
        parent_dirfd,
        parent_walk.root(),
        |parent, leaf| fast_io::secure_chown_at_dirfd(parent, leaf, uid, gid, follow_symlinks),
        || fast_io::secure_chown_at(path, uid, gid, follow_symlinks),
    )
    .map_err(|error| MetadataError::new(crate::error::CHOWN_CONTEXT, path, error))
}

/// Names a failed ownership change after what it altered, as upstream does:
/// `chown` when the owner changes, `chgrp` when only the group does.
///
/// upstream: rsync.c:697-699 - `change_uid ? "chown" : "chgrp"`, where
/// `change_uid` compares the wanted owner with the current one (rsync.c:667).
#[cfg(unix)]
fn ownership_context(owner: Option<u32>, current: Option<&fast_io::EntryMetadata>) -> &'static str {
    let changes_owner = owner.is_some_and(|uid| current.is_none_or(|meta| meta.uid() != uid));
    if changes_owner {
        crate::error::CHOWN_CONTEXT
    } else {
        crate::error::CHGRP_CONTEXT
    }
}

/// fd-based counterpart to [`chown_path`] using the libc `fchown(2)` symbol. See [`chown_path`] for why the call must go through libc rather than a
/// raw syscall (fakeroot `LD_PRELOAD` interposition).
/// upstream: syscall.c:do_fchown() calls the fchown(2) libc symbol.
#[cfg(unix)]
fn chown_fd(
    fd: BorrowedFd<'_>,
    path: &Path,
    owner: Option<u32>,
    group: Option<u32>,
) -> Result<(), MetadataError> {
    fast_io::libc_calls::fchown(fd, owner, group)
        .map_err(|error| MetadataError::new(crate::error::CHOWN_CONTEXT, path, error))
}

/// Emits the upstream level-1 `set uid of`/`set gid of` traces for a chown.
///
/// upstream: `rsync.c:676-686` - `DEBUG_GTE(OWN, 1)` block emitted from
/// `set_file_attrs` before `do_lchown`. The trace fires only for the fields
/// that actually change against `existing`; when `existing` is unknown we
/// emit using `from = 0` to match upstream's behaviour for fresh inodes
/// where `sxp->st` is the just-allocated stat block.
#[cfg(unix)]
fn trace_chown_change(
    destination: &Path,
    owner: Option<u32>,
    group: Option<u32>,
    existing: Option<&fast_io::EntryMetadata>,
) {
    let path = destination.display().to_string();
    if let Some(new_uid) = owner {
        let new_raw: u32 = new_uid;
        let from = existing.map_or(new_raw, fast_io::EntryMetadata::uid);
        if from != new_raw {
            trace_set_uid(&path, from, new_raw);
        }
    }
    if let Some(new_gid) = group {
        let new_raw: u32 = new_gid;
        let from = existing.map_or(new_raw, fast_io::EntryMetadata::gid);
        if from != new_raw {
            trace_set_gid(&path, from, new_raw);
        }
    }
}

/// `(uid_t)-1` / `(gid_t)-1` widened to `u32`. `chown(2)` reads this value as
/// "leave unchanged", so it can never be set as an actual owner.
#[cfg(unix)]
const IMPOSSIBLE_ID: u32 = u32::MAX;

/// Builds upstream's `set_file_attrs()` "impossible to set" warning body.
///
/// Kept pure so the exact wording can be pinned in a unit test. The path is
/// quoted like upstream `full_fname`, and `kind` is `"uid"` or `"gid"`.
/// upstream: rsync.c:702-705 - "uid 4294967295 (-1) is impossible to set on %s".
#[cfg(unix)]
fn impossible_id_message(kind: &str, destination: &Path) -> String {
    format!(
        "{kind} 4294967295 (-1) is impossible to set on \"{}\"",
        destination.display()
    )
}

/// Emits the "impossible to set" warning to stderr, mirroring the crate's other
/// stderr warning helpers (`special::warn_skip_special`,
/// `xattr_stub::warn_xattr_unsupported`) which print the message verbatim.
#[cfg(unix)]
fn warn_impossible_id(kind: &str, destination: &Path) {
    eprintln!("{}", impossible_id_message(kind, destination));
}

/// Returns `true` when a resolved id of `(uid_t)-1` cannot be applied because
/// the destination is not already owned by `-1`.
/// upstream: rsync.c:702-704 - `uid == (uid_t)-1 && sxp->st.st_uid != (uid_t)-1`.
#[cfg(unix)]
fn id_is_impossible(resolved: Option<u32>, pre_chown_id: Option<u32>) -> bool {
    matches!(resolved, Some(IMPOSSIBLE_ID)) && pre_chown_id.unwrap_or(0) != IMPOSSIBLE_ID
}

/// Returns `true` when the pre-chown mode carried setuid/setgid, so the caller
/// must re-stat: `chown` clears those bits on many systems and the later mode
/// compare must observe the post-chown state to restore them.
/// upstream: rsync.c:709-716 - `if (sxp->st.st_mode & (S_ISUID | S_ISGID)) link_stat(...)`.
#[cfg(unix)]
fn suid_sgid_needs_restat(pre_chown_mode: Option<u32>) -> bool {
    pre_chown_mode.is_some_and(|mode| mode & (0o4000 | 0o2000) != 0)
}

/// Performs upstream's post-`do_lchown` bookkeeping from `set_file_attrs()`.
///
/// After the chown succeeds upstream does two things (rsync.c:702-716): warns
/// when a resolved uid/gid is `(uid_t)-1`, and re-stats the destination when it
/// carried setuid/setgid bits. `pre_chown` is the destination's stat captured
/// before the chown. Returns `true` when the caller should refresh its cached
/// destination stat before the permission comparison so the dropped
/// setuid/setgid bits get re-applied.
/// upstream: rsync.c:702-716 set_file_attrs() - impossible-id warning + suid/sgid re-stat.
#[cfg(unix)]
fn post_chown_bookkeeping(
    destination: &Path,
    owner: Option<u32>,
    group: Option<u32>,
    pre_chown: Option<&fast_io::EntryMetadata>,
) -> bool {
    if id_is_impossible(owner, pre_chown.map(fast_io::EntryMetadata::uid)) {
        warn_impossible_id("uid", destination);
    }
    if id_is_impossible(group, pre_chown.map(fast_io::EntryMetadata::gid)) {
        warn_impossible_id("gid", destination);
    }
    suid_sgid_needs_restat(pre_chown.map(fast_io::EntryMetadata::mode))
}

/// Returns `true` when the current process may set a file's group to `gid`
/// without privilege: it is the effective gid or one of the supplementary
/// groups. Mirrors upstream `is_in_group()` (uidlist.c:236-280), the test that
/// gates `FLAG_SKIP_GROUP` for a non-root sender.
///
/// The effective-gid check uses `nix` (libc `getegid`) so the identity matches
/// upstream's libc-based checks; this fallback is never reached under fakeroot,
/// where `gate_preserved_group` short-circuits on the faked-root euid.
///
/// A failing `getgroups` falls back to the effective gid alone, as upstream
/// does (`ngroups = 0`, uidlist.c:243-244), but is reported once on stderr: a
/// denied call (for example by a seccomp allowlist) would otherwise turn every
/// supplementary-group chown into a silent skip.
#[cfg(unix)]
pub(super) fn process_in_group(gid: u32) -> bool {
    crate::identity::effective_gid() == gid || supplementary_groups().contains(&gid)
}

/// The supplementary groups of this process, read once as upstream does. A daemon
/// and `--copy-as` have changed the user before the first file asks.
#[cfg(unix)]
fn supplementary_groups() -> &'static [u32] {
    static GROUPS: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    GROUPS.get_or_init(|| {
        platform::user_db::supplementary_groups().unwrap_or_else(|err| {
            report_getgroups_failed(&err);
            Vec::new()
        })
    })
}

/// Prints the warning and traces it at `Seccomp` 1, which only
/// `--debug=seccomp` reaches: a seccomp allowlist that denies `getgroups` is
/// the usual cause, so the line also lands beside the other sandbox traces.
#[cfg(unix)]
fn report_getgroups_failed(err: &io::Error) {
    let message = getgroups_failed_message(err);
    logging::debug_log!(Seccomp, 1, "{message}");
    eprintln!("{message}");
}

#[cfg(unix)]
fn getgroups_failed_message(err: &io::Error) -> String {
    format!("getgroups failed: {err}; group membership limited to the effective gid")
}

/// Gates a resolved owner UID against process privilege, whether it came from
/// the *preserve* path (`-o`/`-a`) or an explicit `--chown`/`--usermap`
/// override. Mirrors upstream `change_uid = am_root && ...` (rsync.c:667):
/// `preserve_uid` is set identically by `-o`, `--chown`, and `--usermap`
/// (options.c:706,2227,2267), and upstream's gate makes no distinction
/// between them - a non-root process never sets a file's owner uid, so the
/// chown is skipped rather than attempted and failed. Before this gate
/// oc-rsync attempted it and surfaced the resulting `EPERM` as a fatal
/// exit-code-23 error, e.g. under `-aR` when an implied parent directory is
/// owned by another user, or under a non-root `--chown=user:group`.
#[cfg(unix)]
pub(super) fn gate_preserved_owner(owner: Option<u32>, am_root: bool) -> Option<u32> {
    owner.filter(|_| am_root)
}

/// Gates a resolved group GID against process privilege, whether it came from
/// the *preserve* path (`-g`/`-a`) or an explicit `--chown`/`--groupmap`
/// override. Mirrors upstream's `FLAG_SKIP_GROUP` gate (uidlist.c:317), which
/// is set on the mapped id regardless of whether it was reached via
/// `preserve_gid`, `--chown`, or `--groupmap` (options.c:709,2243,2283): a
/// non-root process may only set a group it belongs to, so a non-member group
/// is skipped rather than attempted and failed.
#[cfg(unix)]
pub(super) fn gate_preserved_group(group: Option<u32>, am_root: bool) -> Option<u32> {
    group.filter(|gid| group_is_settable(*gid, am_root))
}

/// Whether this process may set a file's group to `gid`, i.e. whether upstream
/// would leave `FLAG_SKIP_GROUP` clear for it.
///
/// upstream: `uidlist.c:317` - `flag = idlist_ptr == &gidlist && !am_root
/// && !is_in_group(id2) ? FLAG_SKIP_GROUP : 0`. The flag is the negation of
/// this predicate, and its consumers test `!(file->flags & FLAG_SKIP_GROUP)`:
/// the group chown itself (`rsync.c:668`), the itemize `g` column
/// (`generator.c:518`, `:644`), and the `-vv` name line (`log.c:887`). A
/// non-root process that does not belong to `gid` can never set it, so
/// upstream neither attempts the chown nor reports the group as changed.
///
/// `am_root` is upstream's `am_root`, see `MetadataOptions::am_root`.
///
/// Always `true` off unix, where there is no POSIX group to gate.
#[must_use]
pub fn group_is_settable(gid: u32, am_root: bool) -> bool {
    #[cfg(unix)]
    {
        am_root || process_in_group(gid)
    }
    #[cfg(not(unix))]
    {
        let _ = (gid, am_root);
        true
    }
}

/// Whether an entry whose owner is `found` gets another one, where `wanted` is
/// the owner to preserve, if any.
///
/// Only root gives files to somebody else, so for any other user a different
/// owner is no difference.
///
/// `am_root` is upstream's `am_root != 0`, so it is set for `--fake-super` too.
/// See [`crate::MetadataOptions::acts_as_root`].
///
/// upstream: rsync 3.5.3 generator.c `ownership_differs()` and `itemize()`,
/// rsync.c `set_file_attrs()`
#[must_use]
pub fn owner_changes(wanted: Option<u32>, found: Option<u32>, am_root: bool) -> bool {
    am_root && wanted.is_some() && wanted != found
}

/// [`owner_changes`] for the group. One that this process may not set is no
/// difference; see [`group_is_settable`].
#[must_use]
pub fn group_changes(wanted: Option<u32>, found: Option<u32>, am_root: bool) -> bool {
    wanted != found && wanted.is_some_and(|gid| group_is_settable(gid, am_root))
}

/// Resolves the preserved owner of `entry` to a local uid.
///
/// `--usermap` is consulted first on the raw sender id (its rules match numeric
/// ids and names alike, mirroring upstream `recv_add_id`'s uidmap scan). When no
/// rule matches and `--numeric-ids` is off, the sender-transmitted user name
/// (INC_RECURSE `XMIT_USER_NAME_FOLLOWS`) is resolved against the receiver's user
/// database so ownership follows the *name* across hosts with differing id
/// namespaces, rather than re-deriving the name from the receiver's
/// `getpwuid(raw)` - which is wrong when the raw sender id is absent or bound to
/// a different name locally. Without an inline name (local copy) the raw id is
/// round-tripped through the receiver's database exactly as before.
/// upstream: flist.c:1253 recv_user_name / uidlist.c:330 match_uid
#[cfg(unix)]
fn resolve_owner_uid(entry: &protocol::flist::FileEntry, options: &MetadataOptions) -> Option<u32> {
    entry.uid().and_then(|uid| {
        let numeric = options.numeric_ids_enabled();
        let raw = uid;
        let name = entry.user_name();
        // upstream: uidlist.c:296-315 recv_add_id - a `--usermap` rule is scanned
        // FIRST, keyed on the sender-transmitted name (name/wildcard rules) or
        // the raw sender id (numeric rules), before any receiver-local name
        // resolution. The name-list path (non-INC_RECURSE) resolves entries in
        // `remap_flist_ownership_from_id_lists`; this per-entry path serves the
        // INC_RECURSE inline-name case, so the map is consulted only when the
        // sender transmitted an inline name here.
        if let Some(name) = name
            && let Some(mapping) = options.user_mapping()
            && let Ok(Some(target)) = mapping.map_uid_named(raw, Some(name.as_bytes()), numeric)
        {
            return Some(target);
        }
        // upstream: uidlist.c:314-315 - no map rule matched; fall back to
        // user_to_uid(name), i.e. resolve the sender name against the receiver's
        // user database so ownership follows the name across differing id
        // namespaces. Skipped under --numeric-ids (the sender omits names).
        if !numeric && let Some(name) = name {
            let local = lookup_user_by_name(name.as_bytes())
                .ok()
                .flatten()
                .unwrap_or(raw);
            return Some(local);
        }
        // No transmitted name: receiver-local resolution of the raw id.
        map_uid(raw, numeric)
    })
}

/// Resolves the preserved group of `entry` to a local gid.
///
/// The group counterpart of [`resolve_owner_uid`]: `--groupmap` first, then the
/// sender-transmitted group name (INC_RECURSE `XMIT_GROUP_NAME_FOLLOWS`) resolved
/// against the receiver's group database.
/// upstream: flist.c:1265 recv_group_name / uidlist.c:350 match_gid
#[cfg(unix)]
fn resolve_group_gid(entry: &protocol::flist::FileEntry, options: &MetadataOptions) -> Option<u32> {
    entry.gid().and_then(|gid| {
        let numeric = options.numeric_ids_enabled();
        let raw = gid;
        let name = entry.group_name();
        // upstream: uidlist.c:296-315 recv_add_id - see `resolve_owner_uid`; the
        // group `--groupmap` scan is keyed on the sender-transmitted group name
        // (or the raw sender gid for numeric rules) before receiver-local
        // resolution. Consulted per-entry only for the INC_RECURSE inline-name
        // case; the id-list path resolves in
        // `remap_flist_ownership_from_id_lists`.
        if let Some(name) = name
            && let Some(mapping) = options.group_mapping()
            && let Ok(Some(target)) = mapping.map_gid_named(raw, Some(name.as_bytes()), numeric)
        {
            return Some(target);
        }
        if !numeric && let Some(name) = name {
            let local = lookup_group_by_name(name.as_bytes())
                .ok()
                .flatten()
                .unwrap_or(raw);
            return Some(local);
        }
        map_gid(raw, numeric)
    })
}

/// Resolves the target UID and GID after applying overrides, mappings, and
/// numeric-id rules. Returns `(None, None)` when no ownership change is
/// requested.
///
/// Resolution priority: override > mapping > source metadata, matching
/// upstream's chown logic.
/// upstream: rsync.c:set_file_attrs() - UID/GID resolution before chown
#[cfg(unix)]
pub(super) fn resolve_ownership(
    metadata: &fs::Metadata,
    options: &MetadataOptions,
    destination: &Path,
) -> Result<(Option<u32>, Option<u32>), MetadataError> {
    if options.owner_override().is_none()
        && options.group_override().is_none()
        && !options.owner()
        && !options.group()
    {
        return Ok((None, None));
    }

    let owner = if let Some(uid) = options.owner_override() {
        gate_preserved_owner(Some(uid), options.am_root())
    } else if options.owner() {
        let mut raw_uid = metadata.uid();
        if let Some(mapping) = options.user_mapping()
            && let Some(mapped) = mapping
                .map_uid(raw_uid, options.numeric_ids_enabled())
                .map_err(|error| MetadataError::new("apply user mapping", destination, error))?
        {
            raw_uid = mapped;
        }
        gate_preserved_owner(
            map_uid(raw_uid, options.numeric_ids_enabled()),
            options.am_root(),
        )
    } else {
        None
    };
    let group = if let Some(gid) = options.group_override() {
        gate_preserved_group(Some(gid), options.am_root())
    } else if options.group() {
        let mut raw_gid = metadata.gid();
        if let Some(mapping) = options.group_mapping()
            && let Some(mapped) = mapping
                .map_gid(raw_gid, options.numeric_ids_enabled())
                .map_err(|error| MetadataError::new("apply group mapping", destination, error))?
        {
            raw_gid = mapped;
        }
        gate_preserved_group(
            map_gid(raw_gid, options.numeric_ids_enabled()),
            options.am_root(),
        )
    } else {
        None
    };

    Ok((owner, group))
}

/// Returns `true` when the resolved ownership already matches `existing`.
///
/// Compares only the fields that are being changed - `None` values are
/// treated as "no change requested" and always match.
/// upstream: rsync.c:set_file_attrs() - skips chown when uid/gid already match
#[cfg(unix)]
pub(super) fn ownership_matches(
    owner: Option<u32>,
    group: Option<u32>,
    existing: &fast_io::EntryMetadata,
) -> bool {
    owner.is_none_or(|uid| uid == existing.uid()) && group.is_none_or(|gid| gid == existing.gid())
}

/// Applies ownership (chown) to a path without following a symlink there.
///
/// `follow_symlinks` is false for a symlink entry and only selects whether
/// `--fake-super` records the owner elsewhere. Skips the syscall entirely when
/// both resolved UID and GID are `None`, or when the resolved values already
/// match `existing`.
///
/// Under `--fake-super` on Unix targets that follow symlinks (regular files
/// and directories), ownership/mode/rdev are encoded into the
/// `user.rsync.%stat` xattr instead of being applied via `chown`. This mirrors
/// upstream rsync's `set_file_attrs()` behaviour when `am_root < 0`.
///
/// Returns `true` when the destination carried setuid/setgid bits that the
/// chown may have cleared, so the caller must re-stat before the permission
/// comparison (upstream rsync.c:709-716). Returns `false` when no chown ran.
/// upstream: rsync.c:set_file_attrs() - lchown
pub(super) fn set_owner_like(
    metadata: &fs::Metadata,
    destination: &Path,
    follow_symlinks: bool,
    options: &MetadataOptions,
    existing: Option<&fast_io::EntryMetadata>,
) -> Result<bool, MetadataError> {
    #[cfg(unix)]
    {
        // upstream: rsync.c:667-734 - under fake-super no chown runs; the
        // permission step's set_stat_xattr() records uid/gid. Symlinks are
        // excluded because lsetxattr on a symlink is not portable; a Linux
        // placeholder link takes the regular-file path.
        if options.fake_super_enabled() && follow_symlinks {
            return Ok(false);
        }

        let (owner, group) = resolve_ownership(metadata, options, destination)?;

        if owner.is_none() && group.is_none() {
            return Ok(false);
        }

        if let Some(existing) = existing
            && ownership_matches(owner, group, existing)
        {
            return Ok(false);
        }

        // upstream: rsync.c:676-687 - DEBUG_GTE(OWN, 1) fires before do_lchown.
        trace_chown_change(destination, owner, group, existing);

        let walk = options.parent_walk();
        let follow = metadata.is_dir() && walk.names_root(destination);
        chown_path(destination, owner, group, follow, walk, None)
            .map_err(|error| error.with_context(ownership_context(owner, existing)))?;

        // upstream: rsync.c:702-716 - impossible-id warning + suid/sgid re-stat.
        Ok(post_chown_bookkeeping(destination, owner, group, existing))
    }

    #[cfg(not(unix))]
    {
        let _ = destination;
        let _ = metadata;
        let _ = follow_symlinks;
        let _ = existing;
        // Windows cannot chown; warn once when the user asked for ownership.
        super::platform_warn::warn_ownership_unsupported(options);
        Ok(false)
    }
}

/// fd-based variant of [`set_owner_like`] that uses `fchown` instead of `chownat`.
///
/// Under `--fake-super` the open file descriptor is unused; ownership is
/// captured into the `user.rsync.%stat` xattr instead of issuing `fchown`.
///
/// Returns `true` when a re-stat is required after the chown (see
/// [`set_owner_like`]).
#[cfg(unix)]
pub(super) fn set_owner_like_with_fd(
    metadata: &fs::Metadata,
    destination: &Path,
    options: &MetadataOptions,
    fd: BorrowedFd<'_>,
    existing: Option<&fast_io::EntryMetadata>,
) -> Result<bool, MetadataError> {
    // upstream: xattrs.c:set_stat_xattr() under am_root < 0 - skip fchown.
    if options.fake_super_enabled() {
        let _ = fd;
        return Ok(false);
    }

    let (owner, group) = resolve_ownership(metadata, options, destination)?;

    if owner.is_none() && group.is_none() {
        return Ok(false);
    }

    if let Some(existing) = existing
        && ownership_matches(owner, group, existing)
    {
        return Ok(false);
    }

    // upstream: rsync.c:676-687 - DEBUG_GTE(OWN, 1) fires before do_lchown.
    trace_chown_change(destination, owner, group, existing);

    chown_fd(fd, destination, owner, group)
        .map_err(|error| error.with_context(ownership_context(owner, existing)))?;

    // upstream: rsync.c:702-716 - impossible-id warning + suid/sgid re-stat.
    Ok(post_chown_bookkeeping(destination, owner, group, existing))
}

/// Applies ownership from a protocol `FileEntry` on Unix.
///
/// Resolves UID/GID from the entry using overrides, mappings, and numeric-id
/// rules. Delegates to fake-super xattr storage when `--fake-super` is active.
/// Skips the chown syscall when the resolved values already match `cached_meta`.
///
/// Returns `true` when the destination carried setuid/setgid bits that the
/// chown may have cleared, so the caller must re-stat before applying
/// permissions (upstream rsync.c:709-716). Returns `false` when no chown ran.
/// upstream: rsync.c:set_file_attrs() - chown path for receiver-side file entries
#[cfg(unix)]
pub(super) fn apply_ownership_from_entry(
    destination: &Path,
    entry: &protocol::flist::FileEntry,
    options: &MetadataOptions,
    cached_meta: Option<&fast_io::EntryMetadata>,
    parent_dirfd: super::ParentDirFd<'_>,
) -> Result<bool, MetadataError> {
    if !options.owner()
        && !options.group()
        && options.owner_override().is_none()
        && options.group_override().is_none()
    {
        return Ok(false);
    }

    let raw_uid = if let Some(uid_override) = options.owner_override() {
        Some(uid_override)
    } else if options.owner() {
        entry.uid()
    } else {
        None
    };

    let raw_gid = if let Some(gid_override) = options.group_override() {
        Some(gid_override)
    } else if options.group() {
        entry.gid()
    } else {
        None
    };

    // upstream: rsync.c:set_file_attrs() - fake-super stores ownership in xattr
    if options.fake_super_enabled() {
        apply_ownership_via_fake_super(destination, entry, raw_uid, raw_gid)?;
        return Ok(false);
    }

    let owner = if let Some(uid_override) = options.owner_override() {
        gate_preserved_owner(Some(uid_override), options.am_root())
    } else if options.owner() {
        gate_preserved_owner(resolve_owner_uid(entry, options), options.am_root())
    } else {
        None
    };

    let group = if let Some(gid_override) = options.group_override() {
        gate_preserved_group(Some(gid_override), options.am_root())
    } else if options.group() {
        gate_preserved_group(resolve_group_gid(entry, options), options.am_root())
    } else {
        None
    };

    if owner.is_some() || group.is_some() {
        // upstream: rsync.c:set_file_attrs() - skips chown when uid/gid already match
        let needs_chown = match cached_meta {
            Some(meta) => {
                let current_uid = meta.uid();
                let current_gid = meta.gid();
                let desired_uid = owner.unwrap_or(current_uid);
                let desired_gid = group.unwrap_or(current_gid);
                current_uid != desired_uid || current_gid != desired_gid
            }
            None => true,
        };

        if needs_chown {
            // upstream: rsync.c:676-687 - DEBUG_GTE(OWN, 1) fires before do_lchown.
            trace_chown_change(destination, owner, group, cached_meta);

            chown_path(
                destination,
                owner,
                group,
                entry.is_dir() && options.parent_walk().names_root(destination),
                options.parent_walk(),
                parent_dirfd,
            )
            .map_err(|error| error.with_context(ownership_context(owner, cached_meta)))?;

            // upstream: rsync.c:702-716 - impossible-id warning + suid/sgid re-stat.
            return Ok(post_chown_bookkeeping(
                destination,
                owner,
                group,
                cached_meta,
            ));
        }
    }

    Ok(false)
}

/// Applies ownership from a protocol `FileEntry` to a symbolic link on Unix
/// without following the link target.
///
/// Mirrors [`apply_ownership_from_entry`] but uses `AT_SYMLINK_NOFOLLOW` so the
/// `chownat` syscall targets the link itself, matching upstream's
/// `do_lchown(fname, uid, gid)` path in `set_file_attrs()`. Fake-super xattr
/// storage is skipped because `lsetxattr` on symlinks is not portable; upstream
/// rsync also takes the skip path for symlinks under `am_root < 0`.
/// upstream: rsync.c:set_file_attrs() - do_lchown for symlinks
#[cfg(unix)]
pub(super) fn apply_symlink_ownership_from_entry(
    destination: &Path,
    entry: &protocol::flist::FileEntry,
    options: &MetadataOptions,
    cached_meta: Option<&fast_io::EntryMetadata>,
) -> Result<(), MetadataError> {
    if !options.owner()
        && !options.group()
        && options.owner_override().is_none()
        && options.group_override().is_none()
    {
        return Ok(());
    }

    // upstream: rsync.c:set_file_attrs() - fake-super skips lsetxattr on symlinks
    if options.fake_super_enabled() {
        return Ok(());
    }

    let owner = if let Some(uid_override) = options.owner_override() {
        gate_preserved_owner(Some(uid_override), options.am_root())
    } else if options.owner() {
        gate_preserved_owner(resolve_owner_uid(entry, options), options.am_root())
    } else {
        None
    };

    let group = if let Some(gid_override) = options.group_override() {
        gate_preserved_group(Some(gid_override), options.am_root())
    } else if options.group() {
        gate_preserved_group(resolve_group_gid(entry, options), options.am_root())
    } else {
        None
    };

    if owner.is_none() && group.is_none() {
        return Ok(());
    }

    // upstream: rsync.c:set_file_attrs() - skips chown when uid/gid already match
    let needs_chown = match cached_meta {
        Some(meta) => {
            let current_uid = meta.uid();
            let current_gid = meta.gid();
            let desired_uid = owner.unwrap_or(current_uid);
            let desired_gid = group.unwrap_or(current_gid);
            current_uid != desired_uid || current_gid != desired_gid
        }
        None => true,
    };

    if needs_chown {
        trace_chown_change(destination, owner, group, cached_meta);

        chown_path(
            destination,
            owner,
            group,
            false,
            options.parent_walk(),
            None,
        )
        .map_err(|error| error.with_context(ownership_context(owner, cached_meta)))?;

        // upstream: rsync.c:702-705 - impossible-id warning also fires for
        // symlink chowns. The suid/sgid re-stat is irrelevant here because
        // symlinks are never chmod'd, so the returned signal is discarded.
        let _ = post_chown_bookkeeping(destination, owner, group, cached_meta);
    }

    Ok(())
}

/// Stores ownership metadata via fake-super xattr instead of applying directly.
///
/// Used when `--fake-super` is enabled, allowing non-root users to
/// preserve ownership information in extended attributes. Encodes
/// mode, uid, gid, and rdev into a `user.rsync.%stat` xattr.
/// upstream: rsync.c:set_file_attrs() with am_root==0 and fake_super active
#[cfg(unix)]
fn apply_ownership_via_fake_super(
    destination: &Path,
    entry: &protocol::flist::FileEntry,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<(), MetadataError> {
    use crate::fake_super::{FakeSuperStat, load_fake_super, store_fake_super};

    // upstream: xattrs.c:set_stat_xattr() encodes the full mode (S_IFMT + perms)
    // so a later read can rebuild the file type, not just the permission bits.
    let mode = entry.mode();
    let uid = uid.unwrap_or(0);
    let gid = gid.unwrap_or(0);

    let rdev = if entry.file_type().is_device() {
        match (entry.rdev_major(), entry.rdev_minor()) {
            (Some(major), Some(minor)) => Some((major, minor)),
            _ => None,
        }
    } else {
        None
    };

    let stat = FakeSuperStat {
        mode,
        uid,
        gid,
        rdev,
    };

    // upstream: xattrs.c:set_stat_xattr() compares the existing xattr
    // (xattrs.c:1399-1400) so an unchanged stat skips the rewrite. Mirrors
    // `set_file_attrs()`'s "no-op when current state already matches" fast path.
    if let Ok(Some(existing)) = load_fake_super(destination)
        && existing == stat
    {
        return Ok(());
    }

    store_fake_super(destination, &stat)
        .map_err(|error| MetadataError::new("store fake-super metadata", destination, error))
}

/// No-op stub for non-Unix platforms where ownership (`chown`) is not supported.
///
/// Windows/NTFS has no POSIX uid/gid, so the drop is unavoidable - but it must
/// not be silent: when the user requested ownership preservation, warn once
/// (see [`super::platform_warn`]) before returning. Returns `Ok(false)` since no
/// setuid/setgid re-stat is ever needed here.
#[cfg(not(unix))]
pub(super) fn apply_ownership_from_entry(
    _destination: &Path,
    _entry: &protocol::flist::FileEntry,
    options: &MetadataOptions,
    _cached_meta: Option<&fast_io::EntryMetadata>,
    _parent_dirfd: super::ParentDirFd<'_>,
) -> Result<bool, MetadataError> {
    super::platform_warn::warn_ownership_unsupported(options);
    Ok(false)
}

#[cfg(all(test, unix))]
mod own_debug_tests {
    //! `--debug=OWN` level-1 emission tests for the chown helpers.
    //!
    //! These exercise the trace path without performing a real `chownat`
    //! (which would require root). The helper resolves the uid/gid pair
    //! and decides whether each side changed against `existing`; the
    //! pinning is on the upstream wire shapes from `rsync.c:676-687`.

    use super::*;
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};
    use std::fs;
    use std::path::PathBuf;

    fn init_at(level: u8) {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.own = level;
        init(cfg);
        let _ = drain_events();
    }

    fn own_messages() -> Vec<String> {
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug {
                    flag: DebugFlag::Own,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    fn fake_existing(path: &PathBuf) -> fast_io::EntryMetadata {
        fs::write(path, b"").expect("write probe");
        fs::metadata(path).expect("probe metadata").into()
    }

    #[test]
    fn level1_set_uid_emits_with_destination_path() {
        // upstream: rsync.c:678-680 - "set uid of %s from %u to %u".
        init_at(1);

        let tmp = test_support::create_tempdir();
        let path = tmp.path().join("probe");
        let meta = fake_existing(&path);
        let current_uid = u64::from(meta.uid());
        let new_uid = current_uid as u32 ^ 1; // any value distinct from current
        let owner = Some(new_uid);

        trace_chown_change(&path, owner, None, Some(&meta));

        let expected = format!(
            "set uid of {} from {} to {}",
            path.display(),
            current_uid,
            new_uid
        );
        let m = own_messages();
        assert!(
            m.iter().any(|s| s == &expected),
            "missing {expected:?}, got {m:?}"
        );
    }

    #[test]
    fn level1_set_gid_emits_with_destination_path() {
        // upstream: rsync.c:683-685 - "set gid of %s from %u to %u".
        init_at(1);

        let tmp = test_support::create_tempdir();
        let path = tmp.path().join("probe");
        let meta = fake_existing(&path);
        let current_gid = u64::from(meta.gid());
        let new_gid = current_gid as u32 ^ 1;
        let group = Some(new_gid);

        trace_chown_change(&path, None, group, Some(&meta));

        let expected = format!(
            "set gid of {} from {} to {}",
            path.display(),
            current_gid,
            new_gid
        );
        let m = own_messages();
        assert!(
            m.iter().any(|s| s == &expected),
            "missing {expected:?}, got {m:?}"
        );
    }

    #[test]
    fn level1_no_emission_when_uid_unchanged() {
        // upstream: rsync.c:677-681 - `if (change_uid)` gates the uid trace.
        init_at(1);

        let tmp = test_support::create_tempdir();
        let path = tmp.path().join("probe");
        let meta = fake_existing(&path);
        let same_uid = meta.uid() as u32;
        let owner = Some(same_uid);

        trace_chown_change(&path, owner, None, Some(&meta));
        assert!(
            own_messages().is_empty(),
            "uid unchanged must not emit the level-1 trace"
        );
    }

    #[test]
    fn level0_suppresses_set_uid_set_gid() {
        // upstream: DEBUG_GTE(OWN, 1) is false when --debug=OWN is disabled.
        init_at(0);

        let tmp = test_support::create_tempdir();
        let path = tmp.path().join("probe");
        let meta = fake_existing(&path);
        let owner = Some(meta.uid() ^ 1);
        let group = Some(meta.gid() ^ 1);

        trace_chown_change(&path, owner, group, Some(&meta));
        assert!(
            own_messages().is_empty(),
            "level-0 must suppress all OWN traces"
        );
    }

    #[test]
    #[cfg(unix)]
    fn resolves_inline_owner_name_to_local_id() {
        // upstream: flist.c:1253 recv_user_name - the receiver resolves the
        // SENDER-transmitted user name to a LOCAL id so ownership follows the
        // NAME across hosts with differing id namespaces. A raw sender id that
        // does not exist locally must not leak through as the file owner.
        use protocol::flist::FileEntry;

        let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
        entry.set_uid(4_000_123); // no such uid on the receiver
        entry.set_user_name("root".to_string());

        let opts = MetadataOptions::new()
            .preserve_owner(true)
            .numeric_ids(false);
        assert_eq!(
            resolve_owner_uid(&entry, &opts),
            Some(0),
            "sent name 'root' must resolve to local uid 0, not the raw sender id"
        );

        // --numeric-ids keeps the raw sender id (no name resolution).
        let opts_num = MetadataOptions::new()
            .preserve_owner(true)
            .numeric_ids(true);
        assert_eq!(
            resolve_owner_uid(&entry, &opts_num),
            Some(4_000_123),
            "--numeric-ids must keep the raw sender id"
        );
    }

    #[test]
    #[cfg(unix)]
    fn usermap_matches_sender_inline_name_not_raw_id() {
        // upstream: uidlist.c:296-309 recv_add_id - a `--usermap` NAME rule is
        // keyed on the sender-transmitted (inline, INC_RECURSE) name, not a name
        // re-derived from the raw sender id on the receiver. Sender uid 1500 does
        // not exist locally; the inline name "deploy" drives the rule. Target 0
        // is numeric so the assertion needs no /etc/passwd entry.
        use protocol::flist::FileEntry;

        let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
        entry.set_uid(1500);
        entry.set_user_name("deploy".to_string());

        let opts = MetadataOptions::new()
            .preserve_owner(true)
            .numeric_ids(false)
            .with_user_mapping(Some(crate::UserMapping::parse("deploy:0").unwrap()));
        assert_eq!(
            resolve_owner_uid(&entry, &opts),
            Some(0),
            "usermap must match the sender name 'deploy', not the local uid 1500"
        );
    }

    #[test]
    #[cfg(unix)]
    fn usermap_numeric_rule_keys_on_raw_sender_id() {
        // upstream: uidlist.c:303-308 - a numeric `--usermap` rule matches the
        // raw sender id regardless of the transmitted name.
        use protocol::flist::FileEntry;

        let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
        entry.set_uid(1500);
        entry.set_user_name("deploy".to_string());

        let opts = MetadataOptions::new()
            .preserve_owner(true)
            .numeric_ids(false)
            .with_user_mapping(Some(crate::UserMapping::parse("1500:5000").unwrap()));
        assert_eq!(
            resolve_owner_uid(&entry, &opts),
            Some(5000),
            "numeric usermap must map the raw sender id 1500 to 5000"
        );
    }

    #[test]
    #[cfg(unix)]
    fn usermap_wildcard_matches_sender_inline_name() {
        // upstream: uidlist.c:297-299 - NFLAGS_WILD_NAME_MATCH wildmatch on the
        // transmitted name.
        use protocol::flist::FileEntry;

        let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
        entry.set_uid(1500);
        entry.set_user_name("deploy".to_string());

        let opts = MetadataOptions::new()
            .preserve_owner(true)
            .numeric_ids(false)
            .with_user_mapping(Some(crate::UserMapping::parse("dep*:0").unwrap()));
        assert_eq!(
            resolve_owner_uid(&entry, &opts),
            Some(0),
            "wildcard usermap must match the sender name 'deploy'"
        );
    }

    #[test]
    #[cfg(unix)]
    fn groupmap_matches_sender_inline_name_symmetric() {
        // upstream: uidlist.c:350-370 match_gid - group counterpart keyed on the
        // sender-transmitted group name.
        use protocol::flist::FileEntry;

        let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
        entry.set_gid(2500);
        entry.set_group_name("build".to_string());

        let opts = MetadataOptions::new()
            .preserve_group(true)
            .numeric_ids(false)
            .with_group_mapping(Some(crate::GroupMapping::parse("build:0").unwrap()));
        assert_eq!(
            resolve_group_gid(&entry, &opts),
            Some(0),
            "groupmap must match the sender name 'build', not the local gid 2500"
        );
    }
}

#[cfg(all(test, unix))]
mod post_chown_tests {
    //! Decision-path pins for the post-`do_lchown` bookkeeping upstream runs in
    //! `set_file_attrs()` (rsync.c:702-716). These exercise the pure predicates
    //! without needing root so the setuid re-stat and impossible-id warning
    //! logic is covered on CI as well as under a privileged run.

    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn setuid_or_setgid_mode_forces_restat() {
        // upstream: rsync.c:709-716 - a destination carrying setuid/setgid must
        // be re-stat'd after chown because the chown clears those bits; the mode
        // apply then restores them. Without the re-stat a `-p` transfer of a
        // setuid binary whose owner changes would silently drop the setuid bit,
        // because the chmod compare would still see the stale (pre-chown) mode
        // and skip the syscall.
        assert!(suid_sgid_needs_restat(Some(0o4755)), "setuid must re-stat");
        assert!(suid_sgid_needs_restat(Some(0o2755)), "setgid must re-stat");
        assert!(
            suid_sgid_needs_restat(Some(0o6755)),
            "setuid+setgid must re-stat"
        );
    }

    #[test]
    fn plain_mode_skips_restat() {
        // upstream: rsync.c:709 - the re-stat is gated on `S_ISUID | S_ISGID`
        // only; ordinary and sticky-only modes take the cheap path.
        assert!(
            !suid_sgid_needs_restat(Some(0o0755)),
            "plain mode: no re-stat"
        );
        assert!(
            !suid_sgid_needs_restat(Some(0o1755)),
            "sticky-only: no re-stat"
        );
        assert!(!suid_sgid_needs_restat(None), "absent stat: no re-stat");
    }

    #[test]
    fn resolved_minus_one_is_impossible_unless_dest_already_minus_one() {
        // upstream: rsync.c:702-703 - chown treats (uid_t)-1 as "no change", so
        // an owner that resolves to -1 can never be applied and upstream warns,
        // but only when the destination is not already owned by -1.
        assert!(id_is_impossible(Some(u32::MAX), Some(1000)));
        assert!(
            id_is_impossible(Some(u32::MAX), None),
            "a freshly created dest is never owned by -1"
        );
        assert!(
            !id_is_impossible(Some(u32::MAX), Some(u32::MAX)),
            "dest already -1: upstream's `st_uid != -1` guard is false"
        );
        assert!(
            !id_is_impossible(Some(1000), Some(1000)),
            "a real id can be set"
        );
        assert!(!id_is_impossible(None, Some(1000)), "no change requested");
    }

    #[test]
    fn warning_wording_matches_upstream_verbatim() {
        // upstream: rsync.c:702-703 - "uid 4294967295 (-1) is impossible to set
        // on %s\n" with the path quoted by full_fname.
        assert_eq!(
            impossible_id_message("uid", Path::new("/tmp/x")),
            "uid 4294967295 (-1) is impossible to set on \"/tmp/x\""
        );
        assert_eq!(
            impossible_id_message("gid", Path::new("/tmp/x")),
            "gid 4294967295 (-1) is impossible to set on \"/tmp/x\""
        );
    }
    fn seccomp_messages_after_getgroups_failure(level: u8) -> Vec<String> {
        use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};
        let mut cfg = VerbosityConfig::default();
        cfg.debug.seccomp = level;
        init(cfg);
        let _ = drain_events();
        report_getgroups_failed(&io::Error::from_raw_os_error(fast_io::errno::EPERM));
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug {
                    flag: DebugFlag::Seccomp,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn getgroups_failure_is_traced_at_seccomp_level_one_only() {
        // A seccomp-denied getgroups silently narrows group membership to the
        // effective gid; --debug=seccomp must name it, the default must not.
        let expected =
            getgroups_failed_message(&io::Error::from_raw_os_error(fast_io::errno::EPERM));
        assert_eq!(seccomp_messages_after_getgroups_failure(1), vec![expected]);
        assert!(seccomp_messages_after_getgroups_failure(0).is_empty());
    }

    #[test]
    fn getgroups_failure_message_names_the_error_and_the_fallback() {
        let err = io::Error::from_raw_os_error(fast_io::errno::EPERM);
        let message = getgroups_failed_message(&err);
        assert!(message.starts_with("getgroups failed: "), "{message}");
        assert!(message.contains(&err.to_string()), "{message}");
        assert!(message.ends_with("group membership limited to the effective gid"));
    }

    #[test]
    fn bookkeeping_reports_restat_from_a_real_setuid_stat() {
        // End-to-end over a real stat: a setuid file signals the re-stat, a
        // plain file does not. Exercised without root because the owning user
        // may set the setuid bit on a file it owns.
        let dir = test_support::create_tempdir();

        let plain = dir.path().join("plain");
        fs::write(&plain, b"x").expect("write plain");
        let plain_meta = fast_io::EntryMetadata::from(fs::metadata(&plain).expect("stat plain"));
        assert!(
            !post_chown_bookkeeping(&plain, None, None, Some(&plain_meta)),
            "a plain file must not force a re-stat"
        );

        let suid = dir.path().join("suid");
        fs::write(&suid, b"x").expect("write suid");
        fs::set_permissions(&suid, fs::Permissions::from_mode(0o4755)).expect("chmod suid");
        let suid_meta = fast_io::EntryMetadata::from(fs::metadata(&suid).expect("stat suid"));
        if suid_meta.mode() & 0o4000 == 0 {
            // The filesystem refused to retain the setuid bit for this user;
            // the pure predicate is still covered by the tests above.
            return;
        }
        assert!(
            post_chown_bookkeeping(&suid, None, None, Some(&suid_meta)),
            "a setuid file must force a re-stat so the chown-dropped bit is restored"
        );
    }
}

/// WHY: rsync 3.5.2 gates the chown on `am_root` (rsync.c:667) and the chgrp
/// on FLAG_SKIP_GROUP (uidlist.c:317), and `--super` / `--no-super` set
/// `am_root` (options.c:703-704). A non-root `--super` receiver must attempt
/// the chown and report its failure, and a root `--no-super` receiver must
/// leave ownership alone; gating on the euid did the opposite of both.
#[cfg(all(test, unix))]
mod super_mode_gate_tests {
    use super::{
        gate_preserved_group, gate_preserved_owner, group_changes, group_is_settable, owner_changes,
    };
    use crate::MetadataOptions;

    /// A gid this process is not a member of.
    fn foreign_gid() -> u32 {
        (1..65534)
            .find(|gid| !super::process_in_group(*gid))
            .expect("the process belongs to every gid below 65534")
    }

    #[test]
    fn super_mode_replaces_the_euid_as_am_root() {
        let euid_root = crate::am_root();
        assert_eq!(MetadataOptions::new().am_root(), euid_root);
        assert!(MetadataOptions::new().super_mode(Some(true)).am_root());
        assert!(!MetadataOptions::new().super_mode(Some(false)).am_root());
    }

    #[test]
    fn owner_gate_follows_am_root_not_the_euid() {
        assert_eq!(gate_preserved_owner(Some(4001), true), Some(4001));
        assert_eq!(gate_preserved_owner(Some(4001), false), None);
    }

    #[test]
    fn group_gate_lets_am_root_set_a_foreign_group() {
        let gid = foreign_gid();
        assert!(group_is_settable(gid, true));
        assert!(
            !group_is_settable(gid, false),
            "no-super root keeps FLAG_SKIP_GROUP"
        );
        assert_eq!(gate_preserved_group(Some(gid), true), Some(gid));
        assert_eq!(gate_preserved_group(Some(gid), false), None);
    }

    /// WHY: an ordinary user's backup has that user's ids. If the ids of the
    /// source counted, no file of another owner would ever match the last backup.
    #[test]
    fn only_ids_that_can_be_set_are_a_difference() {
        let own = crate::identity::effective_gid();
        let foreign = foreign_gid();
        for am_root in [false, true] {
            assert_eq!(owner_changes(Some(4001), Some(4002), am_root), am_root);
            assert_eq!(group_changes(Some(foreign), Some(own), am_root), am_root);
            assert!(group_changes(Some(own), Some(foreign), am_root));
            assert!(!owner_changes(Some(4001), Some(4001), am_root));
            assert!(!group_changes(Some(own), Some(own), am_root));
            assert!(!owner_changes(None, Some(4002), am_root), "without -o");
            assert!(!group_changes(None, Some(foreign), am_root), "without -g");
        }
    }

    /// WHY: `--fake-super` records any owner, so there it is a difference.
    #[test]
    fn options_ask_for_the_ids_they_preserve() {
        let options = MetadataOptions::new()
            .preserve_owner(true)
            .super_mode(Some(false));
        assert!(!options.changes_owner(Some(4001), Some(4002)));
        assert!(
            options
                .clone()
                .fake_super(true)
                .changes_owner(Some(4001), Some(4002))
        );
        let root = options.super_mode(Some(true));
        assert!(root.changes_owner(Some(4001), Some(4002)));
        assert!(!root.changes_group(Some(4001), Some(4002)), "without -g");
        let chown = root.with_owner_override(Some(4002));
        assert!(!chown.changes_owner(Some(4001), Some(4002)));
        let group_only = MetadataOptions::new()
            .preserve_group(true)
            .super_mode(Some(true));
        assert!(
            !group_only.changes_owner(Some(4001), Some(4002)),
            "without -o"
        );
    }
}
