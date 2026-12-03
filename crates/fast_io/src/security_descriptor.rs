//! Windows security descriptors read from and written to a path as SDDL.
//!
//! The descriptor's owner, group and DACL travel as one SDDL string, so an
//! oc-to-oc transfer can carry an NTFS DACL verbatim. The SACL is never read:
//! reading it needs `SE_SECURITY_NAME`, and rsync has no audit-ACL concept.
//! No upstream counterpart; upstream rsync reads POSIX ACLs only
//! (`acls.c:get_rsync_acl()`).

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetSecurityDescriptorGroup, GetSecurityDescriptorOwner,
    GetSecurityDescriptorSacl, OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SACL_SECURITY_INFORMATION,
    SE_DACL_AUTO_INHERITED, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
};

use crate::to_extended_path;

/// Reads the owner, group and DACL of `path` as an SDDL string.
///
/// # Errors
///
/// Returns the Win32 error as an OS error, so callers can tell a volume
/// without security descriptors (`ERROR_NOT_SUPPORTED`, e.g. FAT32) from a
/// real failure.
pub fn read_sddl(path: &Path) -> io::Result<String> {
    let wide = wide_path(path);
    let info = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated and outlives the call; the null
    // owner/group/ACL out-pointers ask for no separate copies; `descriptor`
    // receives a `LocalAlloc` buffer that `LocalBuffer` frees.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            info,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    let descriptor = LocalBuffer(descriptor);
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    let mut text = ptr::null_mut();
    let mut len: u32 = 0;
    // SAFETY: `descriptor.0` is the valid descriptor read above; `text`
    // receives a `LocalAlloc` buffer that `LocalBuffer` frees.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.0,
            SDDL_REVISION_1,
            info,
            &mut text,
            &mut len,
        )
    };
    let text = LocalBuffer(text.cast());
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if text.0.is_null() {
        return Err(io::Error::other(
            "ConvertSecurityDescriptorToStringSecurityDescriptorW returned null",
        ));
    }
    // SAFETY: on success `text` holds `len` UTF-16 units (the terminator
    // excluded) and stays allocated until `text` drops after this read.
    let units = unsafe { std::slice::from_raw_parts(text.0.cast::<u16>(), len as usize) };
    Ok(String::from_utf16_lossy(units))
}

/// Parses `sddl` and writes the components it names to `path`.
///
/// Components the string does not mention stay untouched. The DACL is
/// written protected unless the string marks it auto-inherited and not
/// protected (see `dacl_protection`). A SACL in the string is applied only
/// when the token holds `SE_SECURITY_NAME`.
///
/// # Errors
///
/// Returns the OS error when the string does not parse or the descriptor
/// cannot be applied.
pub fn write_sddl(path: &Path, sddl: &str) -> io::Result<()> {
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `sddl_wide` is NUL-terminated; `descriptor` receives a
    // `LocalAlloc` buffer that `LocalBuffer` frees; no size is requested.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    };
    let descriptor = LocalBuffer(descriptor);
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if descriptor.0.is_null() {
        return Err(io::Error::other(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW returned null",
        ));
    }
    let parts = DescriptorParts::of(descriptor.0)?;
    if parts.info == 0 {
        return Ok(());
    }

    let wide = wide_path(path);
    // SAFETY: the SID and ACL pointers point into `descriptor`, which stays
    // alive until the end of this function; null pointers are passed only
    // for components absent from `parts.info`. `wide` is NUL-terminated.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            parts.info,
            parts.owner,
            parts.group,
            parts.dacl,
            parts.sacl,
        )
    };
    drop(descriptor);
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

/// The components of a parsed descriptor and the mask naming them.
struct DescriptorParts {
    info: OBJECT_SECURITY_INFORMATION,
    owner: PSID,
    group: PSID,
    dacl: *const ACL,
    sacl: *const ACL,
}

impl DescriptorParts {
    /// Reads the owner, group, DACL and SACL pointers out of `descriptor`.
    /// The pointers borrow from `descriptor` and are valid while it lives.
    fn of(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<Self> {
        let mut owner: PSID = ptr::null_mut();
        let mut group: PSID = ptr::null_mut();
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut sacl: *mut ACL = ptr::null_mut();
        let mut dacl_present = 0;
        let mut sacl_present = 0;
        let mut defaulted = 0;
        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        // SAFETY: `descriptor` is a valid self-relative descriptor owned by
        // the caller; every out-pointer is a live local.
        let ok = unsafe {
            GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted) != 0
                && GetSecurityDescriptorGroup(descriptor, &mut group, &mut defaulted) != 0
                && GetSecurityDescriptorDacl(
                    descriptor,
                    &mut dacl_present,
                    &mut dacl,
                    &mut defaulted,
                ) != 0
                && GetSecurityDescriptorSacl(
                    descriptor,
                    &mut sacl_present,
                    &mut sacl,
                    &mut defaulted,
                ) != 0
                && GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) != 0
        };
        if !ok {
            return Err(io::Error::last_os_error());
        }

        let mut info = 0;
        if !owner.is_null() {
            info |= OWNER_SECURITY_INFORMATION;
        }
        if !group.is_null() {
            info |= GROUP_SECURITY_INFORMATION;
        }
        let dacl = if dacl_present != 0 && !dacl.is_null() {
            info |= DACL_SECURITY_INFORMATION | dacl_protection(control);
            dacl.cast_const()
        } else {
            ptr::null()
        };
        let sacl = if sacl_present != 0 && !sacl.is_null() {
            info |= SACL_SECURITY_INFORMATION;
            sacl.cast_const()
        } else {
            ptr::null()
        };
        Ok(Self {
            info,
            owner,
            group,
            dacl,
            sacl,
        })
    }
}

/// Selects the DACL inheritance flag from the parsed descriptor's control
/// bits.
///
/// The SDDL `P` and `AI` DACL flags parse to `SE_DACL_PROTECTED` and
/// `SE_DACL_AUTO_INHERITED`. An auto-inherited, unprotected DACL is written
/// unprotected so the destination keeps inheriting from its parent. Every
/// other DACL, including one with neither flag (synthesised from a POSIX ACL),
/// is written protected so the destination gains no ACEs the source lacked.
fn dacl_protection(control: u16) -> OBJECT_SECURITY_INFORMATION {
    let auto_inherited = control & SE_DACL_AUTO_INHERITED != 0;
    let protected = control & SE_DACL_PROTECTED != 0;
    if auto_inherited && !protected {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    } else {
        PROTECTED_DACL_SECURITY_INFORMATION
    }
}

/// NUL-terminated wide path in extended-length form, so descriptors past
/// `MAX_PATH` stay reachable.
fn wide_path(path: &Path) -> Vec<u16> {
    to_extended_path(path)
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// A `LocalAlloc` buffer returned by a Win32 call, freed on drop.
struct LocalBuffer(*mut core::ffi::c_void);

impl Drop for LocalBuffer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a Win32 call documented to
            // allocate with `LocalAlloc`, and this guard is its only owner.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only an auto-inherited, unprotected DACL keeps inheriting; anything
    /// else, including a DACL with neither flag, must not pick up parent ACEs.
    #[test]
    fn dacl_protection_is_unprotected_only_for_auto_inherited_unprotected_dacls() {
        let ai = SE_DACL_AUTO_INHERITED;
        let p = SE_DACL_PROTECTED;
        assert_eq!(dacl_protection(ai), UNPROTECTED_DACL_SECURITY_INFORMATION);
        assert_eq!(dacl_protection(p), PROTECTED_DACL_SECURITY_INFORMATION);
        assert_eq!(dacl_protection(p | ai), PROTECTED_DACL_SECURITY_INFORMATION);
        assert_eq!(dacl_protection(0), PROTECTED_DACL_SECURITY_INFORMATION);
    }

    /// A volume path that does not exist reports the OS error code, which
    /// callers use to tell "no descriptor here" from a real failure.
    #[test]
    fn read_of_a_missing_path_reports_the_os_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = read_sddl(&dir.path().join("missing")).expect_err("missing path");
        assert_eq!(err.raw_os_error(), Some(2));
    }

    /// Writing a descriptor and reading it back keeps the DACL and its
    /// protection flag.
    #[test]
    fn write_then_read_round_trips_a_protected_dacl() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").expect("write");
        write_sddl(&file, "D:P(A;;FA;;;WD)").expect("write sddl");
        let sddl = read_sddl(&file).expect("read sddl");
        // Windows may add `AI` when it stores the DACL, so compare the flag
        // set and the ACE rather than the exact string.
        let dacl = &sddl[sddl.find("D:").expect("DACL section") + 2..];
        let (flags, aces) = dacl.split_at(dacl.find('(').expect("ACE list"));
        assert!(flags.contains('P'), "DACL not protected: {sddl}");
        assert!(aces.starts_with("(A;;FA;;;WD)"), "ACE lost: {sddl}");
    }

    #[test]
    fn write_rejects_an_invalid_string() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").expect("write");
        assert!(write_sddl(&file, "not-a-sddl-string").is_err());
    }
}
