//! DACL read/write operations and [`RsyncAcl`] conversion helpers.

use std::io;
use std::path::Path;

use fast_io::security_descriptor::{self, ACCESS_ALLOWED_ACE_TYPE, DaclEntry};
use platform::name_resolution::{account_sid, sid_account};
use protocol::acl::{AclCache, IdAccess, NO_ENTRY, RsyncAcl};

use super::common::{
    access_mask_to_rsync_perms, io_error_is_unsupported, rsync_perms_to_access_mask,
    warn_dropped_aces,
};
use crate::AclIdMapper;
use crate::MetadataError;

/// Reads the DACL of `path` and converts it to an [`RsyncAcl`], reporting
/// every ACE the wire format cannot carry against `path`.
///
/// Returns `Ok(None)` when the path has no DACL or its volume serves none,
/// mirroring upstream's `no_acl_syscall_error()` filter.
///
/// # Errors
///
/// Returns the OS error of any other failure to read the DACL.
pub(super) fn read_path_acl(path: &Path) -> io::Result<Option<RsyncAcl>> {
    let entries = match security_descriptor::read_dacl(path) {
        Ok(Some(entries)) => entries,
        Ok(None) => return Ok(None),
        Err(error) if io_error_is_unsupported(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let (acl, dropped) = dacl_to_rsync_acl(&entries);
    warn_dropped_aces(path, WIRE_INEXPRESSIBLE, &dropped.descriptions);
    Ok(Some(acl))
}

/// Audit clause for the read direction: NTFS ACE -> rsync wire entry.
pub(super) const WIRE_INEXPRESSIBLE: &str = "cannot be expressed in the rsync ACL wire format";

/// Audit clause for the apply direction: rsync wire entry -> NTFS ACE.
const NO_DESTINATION_SID: &str = "could not be mapped to Windows SIDs";

/// Names the ACE-type discriminant byte for an audit message.
///
/// Windows SDK WinNT.h: `ACCESS_ALLOWED_ACE_TYPE` 0x0 .. `SYSTEM_ALARM_ACE_TYPE` 0x3.
fn ace_type_label(ace_type: u8) -> &'static str {
    match ace_type {
        0 => "allow",
        1 => "deny",
        2 => "audit",
        3 => "alarm",
        _ => "unsupported ACE type",
    }
}

/// Iterates the ACEs of a DACL and converts them into a [`RsyncAcl`].
///
/// The POSIX-style rsync ACL wire format carries only allow entries keyed by
/// uid/gid, so deny, audit, alarm and object ACEs have no representation and
/// are dropped. That loss is a documented scope choice, but it must not be
/// silent: every dropped ACE is recorded in the returned [`DroppedAces`] so
/// the caller can emit the same per-file audit trail the apply direction
/// already emits through [`resolve_acl_aces`].
///
/// An ACE whose mask carries no `FR`/`FW`/`FX` bit is skipped WITHOUT being
/// reported: it conveys no POSIX-expressible permission, so nothing is lost.
/// [`resolve_acl_aces`] applies the same rule in the opposite direction.
pub(super) fn dacl_to_rsync_acl(entries: &[Option<DaclEntry>]) -> (RsyncAcl, DroppedAces) {
    let mut acl = RsyncAcl::new();
    let mut dropped = DroppedAces::default();

    for (index, entry) in entries.iter().enumerate() {
        let Some(entry) = entry else {
            dropped.record_description(format!("ACE #{index} (unreadable)"));
            continue;
        };
        let label = ace_type_label(entry.ace_type);
        let resolved = entry.sid.as_deref().and_then(sid_account);

        if entry.ace_type != ACCESS_ALLOWED_ACE_TYPE {
            // Deny, audit, alarm and object ACEs cannot be expressed in the
            // POSIX-style rsync wire format, so they are dropped; the audit
            // record is what keeps the loss visible.
            dropped.record_description(match resolved {
                Some((rid, _, name)) => format!("ACE #{index} ({label} for {name}, id {rid})"),
                None => format!("ACE #{index} ({label})"),
            });
            continue;
        }

        let perms = access_mask_to_rsync_perms(entry.mask);
        if perms == 0 {
            continue;
        }

        let Some((rid, is_group, name)) = resolved else {
            dropped.record_description(format!("ACE #{index} (allow, SID resolves to no account)"));
            continue;
        };

        let name = name.into_bytes();
        let entry = if is_group {
            IdAccess::group_with_name(rid, u32::from(perms), name)
        } else {
            IdAccess::user_with_name(rid, u32::from(perms), name)
        };
        acl.names.push(entry);
    }

    (acl, dropped)
}

/// Reads the DACL for `path` and converts it to an [`RsyncAcl`].
///
/// The unnamed `user_obj`/`group_obj`/`other_obj` slots are derived from
/// the file mode bits because NTFS does not expose POSIX permission bits
/// separately. Named ACEs come from the DACL.
///
/// # Upstream Reference
///
/// Mirrors `get_rsync_acl()` (`acls.c:586-759`). The fall-back to
/// `RsyncAcl::from_mode()` matches upstream's behaviour when no extended
/// ACL is available.
pub fn get_rsync_acl(path: &Path, mode: u32, is_default: bool) -> RsyncAcl {
    if is_default {
        // upstream: acls.c:send_acl() sends a default ACL only for
        // directories (acls.c:892-897), and only POSIX systems have one.
        // NTFS has inherited ACEs but no separate "default ACL" wire entry.
        return RsyncAcl::new();
    }

    let mut acl = match read_path_acl(path) {
        Ok(Some(acl)) => acl,
        Ok(None) | Err(_) => return RsyncAcl::from_mode(mode),
    };
    if acl.user_obj == NO_ENTRY {
        acl.user_obj = ((mode >> 6) & 7) as u8;
    }
    if acl.group_obj == NO_ENTRY {
        acl.group_obj = ((mode >> 3) & 7) as u8;
    }
    if acl.other_obj == NO_ENTRY {
        acl.other_obj = (mode & 7) as u8;
    }
    acl
}

/// Applies parsed ACLs from an [`AclCache`] to a destination file.
///
/// Deviation from upstream: `confine_root` is ignored and the DACL is applied
/// by path. Upstream has no Windows build; its race-safe `SUPPORT_ACL_FD` arm
/// is Linux-only (`configure.ac:1512-1514`).
///
/// # Errors
///
/// Returns [`MetadataError`] on unrecoverable Win32 failures.
///
/// # Upstream Reference
///
/// Mirrors `set_acl()` (`acls.c:1423-1426`) and the receiver flow
/// that consumes the ACL cache populated during file-list reception.
#[allow(clippy::module_name_repetitions)]
pub fn apply_acls_from_cache(
    destination: &Path,
    cache: &AclCache,
    access_ndx: u32,
    default_ndx: Option<u32>,
    follow_symlinks: bool,
    mode: Option<u32>,
    id_map: Option<&AclIdMapper>,
    confine_root: Option<&Path>,
) -> Result<(), MetadataError> {
    if !follow_symlinks {
        return Ok(());
    }

    let _ = confine_root;
    let _ = default_ndx; // Default ACLs are POSIX-only; ignored on Windows.
    // Windows resolves ACL principals by SID/name, not numeric uid/gid, so the
    // POSIX id-list remapper does not apply here.
    let _ = id_map;

    let Some(acl) = cache.get_access(access_ndx) else {
        return Ok(());
    };
    let reconstructed = reconstruct_acl(acl, mode);
    apply_rsync_acl_to_path(destination, &reconstructed)
}

/// Stores parsed ACLs from an [`AclCache`] into `--fake-super` xattrs.
///
/// `--fake-super`'s `%aacl`/`%dacl` stashing is a POSIX-ACL-only mechanism
/// (upstream: `acls.c`'s `am_root < 0` branch operates on `SMB_ACL_T`, which
/// has no Windows equivalent). Windows ACLs are already persisted via their
/// own SDDL xattr (`WINDOWS_SDDL_XATTR_NAME`), so this falls straight through
/// to the normal apply path unchanged - `mode` included, since the sender
/// strips mode-derivable entries before transmitting (`acls.c:142`
/// `rsync_acl_strip_perms()`, called from `send_acl()` at `acls.c:888`) and
/// `reconstruct_acl` needs it to put them back.
///
/// # Errors
///
/// Returns [`MetadataError`] on unrecoverable Win32 failures.
#[allow(clippy::module_name_repetitions)]
pub fn store_acls_via_fake_super(
    destination: &Path,
    cache: &AclCache,
    access_ndx: u32,
    default_ndx: Option<u32>,
    follow_symlinks: bool,
    mode: u32,
) -> Result<(), MetadataError> {
    apply_acls_from_cache(
        destination,
        cache,
        access_ndx,
        default_ndx,
        follow_symlinks,
        Some(mode),
        None,
        None,
    )
}

/// Returns the umask-derived default permissions for `dir`.
///
/// Windows lacks POSIX default ACLs, so this returns `ACCESSPERMS & ~umask`
/// without emitting `--debug=ACL` output. Mirrors upstream's `#ifdef
/// SUPPORT_ACLS` guard at `generator.c:1738-1741`, which only consults the
/// directory's default ACL on POSIX targets.
#[allow(clippy::module_name_repetitions)]
#[must_use]
pub fn default_perms_for_dir(dir: &Path, orig_umask: u32) -> u32 {
    let _ = dir;
    0o777u32 & !(orig_umask & 0o777)
}

/// Restores stripped permission entries from `mode`, mirroring the
/// receiver-side logic in `acl_exacl::reconstruct_acl`.
///
/// # Upstream Reference
///
/// Mirrors `change_sacl_perms()` (`acls.c:1087-1162`).
pub(super) fn reconstruct_acl(acl: &RsyncAcl, mode: Option<u32>) -> RsyncAcl {
    let mut result = acl.clone();
    if let Some(mode) = mode {
        if result.user_obj == NO_ENTRY {
            result.user_obj = ((mode >> 6) & 7) as u8;
        }
        if result.group_obj == NO_ENTRY {
            result.group_obj = ((mode >> 3) & 7) as u8;
        }
        if result.other_obj == NO_ENTRY {
            result.other_obj = (mode & 7) as u8;
        }
        if !result.names.is_empty() && result.mask_obj == NO_ENTRY {
            result.mask_obj = ((mode >> 3) & 7) as u8;
        }
    }
    result
}

/// A per-file audit record of ACL entries whose principal could not be
/// resolved to a Windows SID during apply.
///
/// Cross-domain transfers routinely carry principals with no counterpart on
/// the destination host. Rather than discarding those entries behind a single
/// rate-limited warning, each dropped entry is captured with enough identity
/// (account name plus synthetic uid/gid) to give operators a complete
/// per-file trail of exactly what was lost.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DroppedAces {
    /// Human-readable identifiers of the dropped entries, in ACL order.
    pub(super) descriptions: Vec<String>,
}

impl DroppedAces {
    /// Returns `true` when no entry was dropped.
    pub(super) fn is_empty(&self) -> bool {
        self.descriptions.is_empty()
    }

    /// Records a dropped entry, capturing enough identity to audit the loss.
    fn record(&mut self, entry: &IdAccess) {
        let kind = if entry.is_user() { "uid" } else { "gid" };
        let desc = match entry.name.as_ref() {
            Some(name) => format!("{} ({kind} {})", String::from_utf8_lossy(name), entry.id),
            None => format!("{kind} {}", entry.id),
        };
        self.record_description(desc);
    }

    /// Records an already-formatted description.
    ///
    /// The read direction identifies losses by ACE position and type rather
    /// than by [`IdAccess`], because the entries it drops never become
    /// [`IdAccess`] values in the first place.
    fn record_description(&mut self, description: String) {
        self.descriptions.push(description);
    }
}

/// Resolves each named ACE in `acl` to a Windows SID and access mask.
///
/// Entries whose principal cannot be resolved (missing name, non-UTF-8 name,
/// or an account-name lookup that fails on this host) are not silently
/// discarded: they are recorded in the returned [`DroppedAces`] so the caller
/// can emit a per-file audit trail. Zero-permission entries are skipped
/// without being reported as dropped, mirroring the read-side perms filter.
pub(super) fn resolve_acl_aces(acl: &RsyncAcl) -> (Vec<Vec<u8>>, Vec<u32>, DroppedAces) {
    let mut sids: Vec<Vec<u8>> = Vec::with_capacity(acl.names.len());
    let mut masks: Vec<u32> = Vec::with_capacity(acl.names.len());
    let mut dropped = DroppedAces::default();

    for entry in acl.names.iter() {
        let Some(name) = entry.name.as_ref() else {
            dropped.record(entry);
            continue;
        };
        let Ok(name_str) = std::str::from_utf8(name) else {
            dropped.record(entry);
            continue;
        };
        let Some(sid_buf) = account_sid(name_str) else {
            dropped.record(entry);
            continue;
        };
        let mask = rsync_perms_to_access_mask(entry.permissions() as u8);
        if mask == 0 {
            continue;
        }
        sids.push(sid_buf);
        masks.push(mask);
    }

    (sids, masks, dropped)
}

/// Applies the ACEs in `acl.names` to `path` by building a new DACL with
/// one access-allowed ACE per resolvable named entry.
///
/// Unmappable ACEs are dropped and surfaced through a per-file audit
/// diagnostic naming each lost principal (see [`resolve_acl_aces`]); when no
/// entry survives the mapping, no DACL is written so the destination retains
/// its inherited permissions. Deviation from upstream: upstream applies every
/// named entry, keeping an unmapped id verbatim (`uidlist.c:281-282`).
pub(super) fn apply_rsync_acl_to_path(path: &Path, acl: &RsyncAcl) -> Result<(), MetadataError> {
    if acl.names.is_empty() {
        return Ok(());
    }

    let (sids, masks, dropped) = resolve_acl_aces(acl);

    if !dropped.is_empty() {
        warn_dropped_aces(path, NO_DESTINATION_SID, &dropped.descriptions);
    }

    if sids.is_empty() {
        return Ok(());
    }

    let entries: Vec<(Vec<u8>, u32)> = sids.into_iter().zip(masks).collect();
    match security_descriptor::write_allow_dacl(path, &entries) {
        Err(error) if !io_error_is_unsupported(&error) => {
            Err(MetadataError::new("write DACL", path, error))
        }
        _ => Ok(()),
    }
}
