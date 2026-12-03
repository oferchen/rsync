//! Shared helpers, constants, and RAII wrappers used by the Windows ACL
//! submodules.

use std::io;
use std::path::Path;
use std::sync::Once;

use windows::Win32::Foundation::ERROR_NOT_SUPPORTED;
use windows::Win32::Storage::FileSystem::{
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};

/// Permission bit corresponding to the rsync `read` bit (0x4).
pub(super) const RSYNC_PERM_READ: u8 = 0x4;
/// Permission bit corresponding to the rsync `write` bit (0x2).
pub(super) const RSYNC_PERM_WRITE: u8 = 0x2;
/// Permission bit corresponding to the rsync `execute` bit (0x1).
pub(super) const RSYNC_PERM_EXECUTE: u8 = 0x1;

/// Emits a one-time warning about partial ACL application.
///
/// Cross-platform ACL transmission is inherently lossy (POSIX UID/GID vs
/// Windows SIDs); the warning informs operators when a particular file's
/// DACL could not be applied verbatim so they can audit the destination.
pub(super) fn warn_partial_apply() {
    static WARN_ONCE: Once = Once::new();
    WARN_ONCE.call_once(|| {
        eprintln!(
            "warning: some ACL entries could not be mapped to Windows SIDs and were dropped \
             (cross-platform ACL transmission is best-effort)"
        );
    });
}

/// Emits a per-file audit record naming the ACL entries that were discarded,
/// with `reason` supplying the direction-specific clause.
///
/// Both directions of the NTFS<->rsync ACL translation are lossy, and both
/// report through this one funnel: the apply direction loses principals with
/// no SID on the destination host, and the read direction loses every ACE the
/// POSIX-style wire format cannot express (deny, audit, alarm, object).
/// Lossiness is a documented scope choice; silence would not be.
///
/// Unlike [`warn_partial_apply`], this diagnostic is not rate-limited and
/// names each dropped entry: cross-domain transfers can lose different
/// entries on different files, and operators need a complete per-file trail
/// of exactly what was discarded rather than a single opaque warning. No
/// upstream counterpart: upstream never drops an entry, so it has nothing to
/// report.
pub(super) fn warn_dropped_aces(path: &Path, reason: &str, dropped: &[String]) {
    if dropped.is_empty() {
        return;
    }
    eprintln!(
        "warning: {}: ACL entries {reason} and were dropped ({} total): {}",
        path.display(),
        dropped.len(),
        dropped.join(", "),
    );
}

/// Returns `true` when the error indicates the volume does not serve a
/// security descriptor (e.g. FAT32 mounts) or the path is not addressable.
///
/// Counterpart of upstream `no_acl_syscall_error()` (`lib/sysacls.c:2922-2944`),
/// which swallows ENOTSUP-style errors. Deviation from upstream:
/// `ERROR_FILE_NOT_FOUND` is also swallowed; upstream swallows `ENOENT` only on
/// macOS.
pub(super) fn io_error_is_unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code)
            // ERROR_NOT_SUPPORTED (50), ERROR_INVALID_FUNCTION (1),
            // ERROR_FILE_NOT_FOUND (2).
            if code == ERROR_NOT_SUPPORTED.0 as i32
                || code == 1
                || code == 2
    )
}

/// Maps Windows file-access mask bits to rsync 3-bit rwx permissions.
///
/// Inheritance and synchronisation flags are intentionally collapsed
/// into the rwx triplet because the rsync wire protocol cannot represent
/// them.
pub(super) fn access_mask_to_rsync_perms(mask: u32) -> u8 {
    let mut bits: u8 = 0;
    if mask & FILE_GENERIC_READ.0 == FILE_GENERIC_READ.0 {
        bits |= RSYNC_PERM_READ;
    }
    if mask & FILE_GENERIC_WRITE.0 == FILE_GENERIC_WRITE.0 {
        bits |= RSYNC_PERM_WRITE;
    }
    if mask & FILE_GENERIC_EXECUTE.0 == FILE_GENERIC_EXECUTE.0 {
        bits |= RSYNC_PERM_EXECUTE;
    }
    bits
}

/// Reverse of [`access_mask_to_rsync_perms`]: builds a Win32 access mask.
pub(super) fn rsync_perms_to_access_mask(perms: u8) -> u32 {
    let mut mask: u32 = 0;
    if perms & RSYNC_PERM_READ != 0 {
        mask |= FILE_GENERIC_READ.0;
    }
    if perms & RSYNC_PERM_WRITE != 0 {
        mask |= FILE_GENERIC_WRITE.0;
    }
    if perms & RSYNC_PERM_EXECUTE != 0 {
        mask |= FILE_GENERIC_EXECUTE.0;
    }
    mask
}
