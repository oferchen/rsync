//! Read filesystem ACLs and translate them into the rsync wire representation.

use std::io;
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use exacl::AclOption;
use exacl::{AclEntryKind, getfacl};
use protocol::acl::{IdAccess, NO_ENTRY, RsyncAcl};

use super::error::{is_unsupported_error, with_os_errno};
use super::perms::exacl_perms_to_rsync;
use crate::id_lookup::{lookup_group_by_name, lookup_user_by_name};

/// Resolves an `exacl` named-entry string into a numeric id plus, when the OS
/// supplied a real (non-numeric) name, the name bytes to ship on the wire.
///
/// `exacl` reports a named user/group entry either as a bare numeric id string
/// (when the uid/gid has no passwd/group entry) or as a resolved name. A
/// numeric string is used directly with no wire name. A real name is resolved
/// to its local id via NSS (`getpwnam_r`/`getgrnam_r`) and preserved so the
/// receiver can remap by name - mirroring upstream `add_uid`/`add_gid` in
/// `send_ida_entries()` (`acls.c:821-825`), which sends the name unless
/// `--numeric-ids`.
fn resolve_named_entry(name: &str, is_user: bool) -> (u32, Option<Vec<u8>>) {
    if let Ok(id) = name.parse::<u32>() {
        return (id, None);
    }
    let resolved = if is_user {
        lookup_user_by_name(name.as_bytes()).ok().flatten()
    } else {
        lookup_group_by_name(name.as_bytes()).ok().flatten()
    };
    (resolved.unwrap_or(0), Some(name.as_bytes().to_vec()))
}

/// Reads the filesystem ACL for `path` and converts it to an [`RsyncAcl`].
///
/// Returns a populated `RsyncAcl` with base entries (user_obj, group_obj,
/// mask_obj, other_obj) and any named user/group entries. When the filesystem
/// does not support ACLs or the path does not exist, returns a fake ACL
/// derived from `mode` (matching upstream's fallback behavior).
///
/// # Arguments
///
/// * `path` - File or directory to read ACLs from
/// * `mode` - File mode bits used as fallback when no ACL is available
/// * `is_default` - If true, reads the default ACL (for directories only)
///
/// # Upstream Reference
///
/// Mirrors `get_rsync_acl()` (`acls.c:586-759`) for the path-based read.
///
/// Deviation from upstream: a read error that `no_acl_syscall_error()` does not
/// classify is reported by upstream as `get_acl: sys_acl_get_file` and fails
/// with -1 (`acls.c:752-755`); this function falls back to the mode-derived ACL
/// instead. Upstream's sender then drops the entry, and so does oc's sender,
/// which reads through `LocalAcls::read` and `read_sender_acl` as it builds
/// each entry; this lenient read serves only the destination-side comparison.
pub fn get_rsync_acl(path: &Path, mode: u32, is_default: bool) -> RsyncAcl {
    read_rsync_acl(path, mode, is_default).unwrap_or_else(|_| mode_acl(mode, is_default))
}

/// The ACL upstream pretends a file has when it cannot read a real one: the
/// one `mode` implies, or none for a default ACL.
///
/// upstream: acls.c:748-751 - `rsync_acl_fake_perms()` for the access type.
fn mode_acl(mode: u32, is_default: bool) -> RsyncAcl {
    if is_default {
        RsyncAcl::new()
    } else {
        RsyncAcl::from_mode(mode)
    }
}

/// Reads the filesystem ACL for `path`, failing where upstream fails.
///
/// A filesystem without ACLs yields the ACL `mode` implies, as in
/// [`get_rsync_acl`]; any other read error is returned, so the caller can
/// report it and drop the entry.
///
/// upstream: acls.c:740-756 get_rsync_acl() - `no_acl_syscall_error()`
/// fakes the ACL, every other errno prints `get_acl: sys_acl_get_file` and
/// fails with -1.
pub(super) fn read_rsync_acl(path: &Path, mode: u32, is_default: bool) -> io::Result<RsyncAcl> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let option = if is_default {
        Some(AclOption::DEFAULT_ACL)
    } else {
        Some(AclOption::ACCESS_ACL)
    };
    #[cfg(target_os = "macos")]
    let option = {
        let _ = is_default;
        None
    };

    let entries = match getfacl(path, option).map_err(with_os_errno) {
        Ok(e) => e,
        Err(e) if is_unsupported_error(&e) => return Ok(mode_acl(mode, is_default)),
        Err(e) => return Err(e),
    };

    if entries.is_empty() {
        return Ok(mode_acl(mode, is_default));
    }

    let mut acl = RsyncAcl::new();

    for entry in &entries {
        let perms = exacl_perms_to_rsync(entry.perms);
        match entry.kind {
            AclEntryKind::User if entry.name.is_empty() => {
                // upstream: acls.c:288-293 unpack_smb_acl() - user_obj from unnamed User entry
                if acl.user_obj == NO_ENTRY {
                    acl.user_obj = perms;
                }
            }
            AclEntryKind::Group if entry.name.is_empty() => {
                // upstream: acls.c:294-299 - group_obj from unnamed Group entry
                if acl.group_obj == NO_ENTRY {
                    acl.group_obj = perms;
                }
            }
            // upstream: acls.c:300-311 - mask and other POSIX entries
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            AclEntryKind::Mask => {
                if acl.mask_obj == NO_ENTRY {
                    acl.mask_obj = perms;
                }
            }
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            AclEntryKind::Other => {
                if acl.other_obj == NO_ENTRY {
                    acl.other_obj = perms;
                }
            }
            AclEntryKind::User => {
                // upstream: acls.c:313-315 - named user ACE. Resolve the name to
                // a numeric id and keep it for the wire so the receiver remaps
                // by name (upstream add_uid, acls.c:823).
                let (uid, name) = resolve_named_entry(&entry.name, true);
                acl.names.push(match name {
                    Some(name) => IdAccess::user_with_name(uid, u32::from(perms), name),
                    None => IdAccess::user(uid, u32::from(perms)),
                });
            }
            AclEntryKind::Group => {
                // upstream: acls.c:316-317 - named group ACE. As above via
                // upstream add_gid (acls.c:825).
                let (gid, name) = resolve_named_entry(&entry.name, false);
                acl.names.push(match name {
                    Some(name) => IdAccess::group_with_name(gid, u32::from(perms), name),
                    None => IdAccess::group(gid, u32::from(perms)),
                });
            }
            _ => {}
        }
    }

    // upstream: acls.c:614-623 - fill NO_ENTRY base entries from mode
    if acl.user_obj == NO_ENTRY {
        acl.user_obj = ((mode >> 6) & 7) as u8;
    }
    if acl.group_obj == NO_ENTRY {
        acl.group_obj = ((mode >> 3) & 7) as u8;
    }
    if acl.other_obj == NO_ENTRY {
        acl.other_obj = (mode & 7) as u8;
    }

    Ok(acl)
}

#[cfg(test)]
mod tests {
    use super::resolve_named_entry;
    use crate::id_lookup::lookup_user_by_name;

    #[test]
    fn numeric_name_passes_through_without_wire_name() {
        // A bare numeric id (no passwd/group entry) is used as-is and carries
        // no wire name.
        assert_eq!(resolve_named_entry("4242", true), (4242, None));
        assert_eq!(resolve_named_entry("0", false), (0, None));
    }

    #[test]
    fn real_username_resolves_via_nss_and_keeps_name() {
        // "daemon" is uid 1 on both Linux and macOS. The old
        // `parse().unwrap_or(0)` collapsed it to root and dropped the name;
        // the fix must resolve the real uid via NSS and preserve the name so
        // the receiver can remap by name.
        let Some(daemon_uid) = lookup_user_by_name(b"daemon").ok().flatten() else {
            return; // environment without a "daemon" account: skip
        };
        let (id, name) = resolve_named_entry("daemon", true);
        assert_eq!(
            id, daemon_uid,
            "named entry must resolve via NSS, not coerce to 0"
        );
        assert_ne!(id, 0, "regression: a real username silently became root");
        assert_eq!(name.as_deref(), Some(&b"daemon"[..]));
    }

    #[test]
    fn unknown_name_still_ships_so_receiver_can_remap() {
        // An unmappable name must still travel on the wire (id falls back to 0)
        // so the receiver's name-based remap gets a chance, rather than being
        // silently replaced by a nameless root entry.
        let (id, name) = resolve_named_entry("oc_rsync_nonexistent_principal_zzz", true);
        assert_eq!(id, 0);
        assert_eq!(
            name.as_deref(),
            Some(&b"oc_rsync_nonexistent_principal_zzz"[..])
        );
    }
}
