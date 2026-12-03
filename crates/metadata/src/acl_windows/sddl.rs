//! SDDL grammar parse/format helpers plus the SDDL round-trip wrappers
//! over `fast_io::security_descriptor`.

use std::io;
use std::path::Path;

use super::common::{
    RSYNC_PERM_EXECUTE, RSYNC_PERM_READ, RSYNC_PERM_WRITE, access_mask_to_rsync_perms,
};

/// SDDL "Everyone" well-known SID alias.
pub(super) const SDDL_EVERYONE: &str = "WD";
/// SDDL "Authenticated Users" alias - mapped to the `other` triplet when
/// no explicit Everyone ACE is present.
pub(super) const SDDL_AUTHENTICATED_USERS: &str = "AU";

/// Reads the security descriptor at `path` and returns it serialised as
/// an SDDL string.
///
/// The descriptor includes owner, group, and DACL components. SACL data
/// is not requested because it would require `SE_SECURITY_NAME`, which
/// standard accounts lack.
///
/// # Errors
///
/// Returns the Win32 error as an OS error. Filesystems that do not support
/// security descriptors (FAT32, network mounts) report `ERROR_NOT_SUPPORTED`,
/// which `io_error_is_unsupported` recognises.
///
/// # Platform Reference
///
/// No upstream counterpart (`fast_io::security_descriptor::read_sddl`); see
/// `docs/design/windows-ntfs-acl-support.md` section 4.2.
pub fn read_dacl_sddl(path: &Path) -> io::Result<String> {
    fast_io::security_descriptor::read_sddl(path)
}

/// Parses an SDDL string and writes it to `path` as the security
/// descriptor for owner, group, and DACL components.
///
/// The DACL protection flag follows the descriptor's own `P`/`AI` flags; see
/// `docs/design/windows-ntfs-acl-support.md` section 5.2. SACL entries are
/// applied only when the calling token holds `SE_SECURITY_NAME`.
///
/// # Errors
///
/// Returns the OS error for SDDL parse failures or Win32 failures while
/// applying the descriptor.
///
/// # Platform Reference
///
/// No upstream counterpart (`fast_io::security_descriptor::write_sddl`); see
/// `docs/design/windows-ntfs-acl-support.md` section 4.2.
pub fn write_dacl_sddl(path: &Path, sddl: &str) -> io::Result<()> {
    fast_io::security_descriptor::write_sddl(path, sddl)
}

/// Decodes an SDDL rights string into rsync rwx permission bits.
///
/// Recognised single-letter tokens follow Microsoft's SDDL grammar:
///
/// - `FA` (file all) -> rwx
/// - `FR` (file generic read) -> r
/// - `FW` (file generic write) -> w
/// - `FX` (file generic execute) -> x
/// - `GA`/`GR`/`GW`/`GX` (generic all/read/write/execute) -> same mapping
///
/// Hex masks (`0x...`) are decoded via [`access_mask_to_rsync_perms`].
/// Unknown tokens contribute zero bits, matching the design doc's
/// "non-rwx access bits collapsed" rule.
pub(super) fn sddl_rights_to_perms(rights: &str) -> u8 {
    if let Some(hex) = rights
        .strip_prefix("0x")
        .or_else(|| rights.strip_prefix("0X"))
    {
        if let Ok(mask) = u32::from_str_radix(hex, 16) {
            return access_mask_to_rsync_perms(mask);
        }
        return 0;
    }
    let mut perms: u8 = 0;
    let bytes = rights.as_bytes();
    let mut idx = 0;
    while idx + 1 < bytes.len() {
        let token = &rights[idx..idx + 2];
        match token {
            "FA" | "GA" => perms |= RSYNC_PERM_READ | RSYNC_PERM_WRITE | RSYNC_PERM_EXECUTE,
            "FR" | "GR" => perms |= RSYNC_PERM_READ,
            "FW" | "GW" => perms |= RSYNC_PERM_WRITE,
            "FX" | "GX" => perms |= RSYNC_PERM_EXECUTE,
            _ => {}
        }
        idx += 2;
    }
    perms
}

/// Encodes rsync rwx permission bits as an SDDL rights string.
///
/// Always emits the canonical two-letter file-access tokens (`FR`, `FW`,
/// `FX`) so the result round-trips through [`sddl_rights_to_perms`].
/// Returns an empty string for zero perms; the caller is expected to
/// skip empty ACEs.
pub(super) fn perms_to_sddl_rights(perms: u8) -> String {
    let mut out = String::with_capacity(6);
    if perms & RSYNC_PERM_READ != 0 {
        out.push_str("FR");
    }
    if perms & RSYNC_PERM_WRITE != 0 {
        out.push_str("FW");
    }
    if perms & RSYNC_PERM_EXECUTE != 0 {
        out.push_str("FX");
    }
    out
}

/// Splits an SDDL string into its `O:` / `G:` / `D:` / `S:` sections.
///
/// Returns `(owner, group, dacl, sacl)` where each component is `None`
/// when the corresponding header is absent. The `dacl` and `sacl`
/// payloads include the parenthesised ACE list but exclude any trailing
/// section flags (e.g. `P`, `AI`).
pub(super) fn split_sddl(sddl: &str) -> (Option<&str>, Option<&str>, Option<&str>, Option<&str>) {
    fn section<'a>(sddl: &'a str, marker: &str) -> Option<&'a str> {
        let start = sddl.find(marker)?;
        let after = &sddl[start + marker.len()..];
        let mut depth: i32 = 0;
        for (idx, ch) in after.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => depth -= 1,
                ':' if depth == 0 && idx >= 1 => {
                    let header_start = idx - 1;
                    let prev = after.as_bytes()[header_start];
                    if matches!(prev, b'O' | b'G' | b'D' | b'S') {
                        return Some(after[..header_start].trim());
                    }
                }
                _ => {}
            }
        }
        Some(after.trim())
    }
    (
        section(sddl, "O:"),
        section(sddl, "G:"),
        section(sddl, "D:"),
        section(sddl, "S:"),
    )
}

/// Parsed SDDL ACE: `(type;flags;rights;object_guid;inherit_guid;trustee)`.
pub(super) struct ParsedAce<'a> {
    pub(super) ace_type: &'a str,
    pub(super) flags: &'a str,
    pub(super) rights: &'a str,
    pub(super) trustee: &'a str,
}

/// Parses the ACE list in a DACL section.
///
/// Each ACE is expected to use the canonical six-field form. ACEs with
/// fewer fields are skipped. The `dacl` argument may carry leading
/// section flags such as `P` or `AI` ahead of the first `(`; those are
/// discarded.
pub(super) fn parse_aces(dacl: &str) -> Vec<ParsedAce<'_>> {
    let mut out = Vec::new();
    let mut rest = dacl;
    while let Some(open) = rest.find('(') {
        let Some(close_rel) = rest[open + 1..].find(')') else {
            break;
        };
        let inner = &rest[open + 1..open + 1 + close_rel];
        let fields: Vec<&str> = inner.splitn(6, ';').collect();
        if fields.len() == 6 {
            out.push(ParsedAce {
                ace_type: fields[0],
                flags: fields[1],
                rights: fields[2],
                trustee: fields[5],
            });
        }
        rest = &rest[open + 1 + close_rel + 1..];
    }
    out
}
