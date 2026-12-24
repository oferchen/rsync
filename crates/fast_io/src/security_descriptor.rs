//! Windows security descriptors read from and written to a path, as SDDL or
//! as a list of DACL entries.
//!
//! The entry is opened first, below the destination in its held directory, and
//! the descriptor goes through that handle. A link is followed; one that leaves
//! the destination is refused ([`crate::is_symlink_refusal`]).
//!
//! The descriptor's owner, group and DACL travel as one SDDL string, so an
//! oc-to-oc transfer can carry an NTFS DACL verbatim. The entry list serves
//! the lossy mapping to and from rsync's POSIX-style ACL wire format. The SACL is never read:
//! reading it needs `SE_SECURITY_NAME`, and rsync has no audit-ACL concept.
//! No upstream counterpart; upstream rsync reads POSIX ACLs only
//! (`acls.c:get_rsync_acl()`).

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, ACL_SIZE_INFORMATION, AclSizeInformation,
    AddAccessAllowedAce, DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetAce,
    GetAclInformation, GetLengthSid, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
    GetSecurityDescriptorGroup, GetSecurityDescriptorOwner, GetSecurityDescriptorSacl,
    InitializeAcl, IsValidSid, OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SACL_SECURITY_INFORMATION,
    SE_DACL_AUTO_INHERITED, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
};

pub use windows_sys::Win32::Storage::FileSystem::{
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};
use windows_sys::Win32::Storage::FileSystem::{READ_CONTROL, WRITE_DAC, WRITE_OWNER};
use windows_sys::Win32::System::SystemServices::ACCESS_SYSTEM_SECURITY;

use crate::win_held_dir::{LastName, Outside, open_entry};

/// Opens `path` to read its descriptor and for what else `access` names.
///
/// It is opened for its attributes, too: without that right Windows takes a
/// file for a directory when it adds the inherited entries, and gives it the
/// ones that are meant for directories (measured on Windows Server 2025).
fn open(path: &Path, access: u32) -> io::Result<File> {
    open_entry(
        path,
        READ_CONTROL | access,
        LastName::Followed,
        Outside::Allowed,
    )
}

/// Reads the owner, group and DACL of `path` as an SDDL string.
///
/// # Errors
///
/// Returns the Win32 error as an OS error, so callers can tell a volume
/// without security descriptors (`ERROR_NOT_SUPPORTED`, e.g. FAT32) from a
/// real failure.
pub fn read_sddl(path: &Path) -> io::Result<String> {
    let entry = open(path, 0)?;
    let info = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `entry` stays open across the call; the null
    // owner/group/ACL out-pointers ask for no separate copies; `descriptor`
    // receives a `LocalAlloc` buffer that `LocalBuffer` frees.
    let status = unsafe {
        GetSecurityInfo(
            entry.as_raw_handle(),
            SE_FILE_OBJECT,
            info,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut descriptor,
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
            &raw mut text,
            &raw mut len,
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
            &raw mut descriptor,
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

    let entry = open(path, parts.access())?;
    // SAFETY: the SID and ACL pointers point into `descriptor`, which stays
    // alive until the end of this function; null pointers are passed only
    // for components absent from `parts.info`. `entry` stays open.
    let status = unsafe {
        SetSecurityInfo(
            entry.as_raw_handle(),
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

/// WinNT.h `ACCESS_ALLOWED_ACE_TYPE`: the ACE type byte of an allow entry.
pub const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

/// WinNT.h `SYSTEM_ALARM_ACE_TYPE`: types 0 (allow) to 3 (alarm) share the
/// `header + Mask + SidStart` layout; object ACEs (5-8) put a GUID first.
const LAST_PLAIN_ACE_TYPE: u8 = 3;

/// One entry of a DACL, copied out of the descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaclEntry {
    /// The ACE type byte (`ACCESS_ALLOWED_ACE_TYPE` for an allow entry).
    pub ace_type: u8,
    /// The access mask.
    pub mask: u32,
    /// The trustee's SID bytes; `None` for object ACEs, whose SID follows
    /// an object GUID, and for an entry whose SID is malformed.
    pub sid: Option<Vec<u8>>,
}

/// Reads the DACL of `path` as a list of entries, in ACL order.
///
/// Returns `Ok(None)` when the descriptor carries no DACL. An entry the
/// system cannot return is listed as `None` so callers can report it.
///
/// # Errors
///
/// Returns the Win32 error as an OS error, as [`read_sddl`] does.
pub fn read_dacl(path: &Path) -> io::Result<Option<Vec<Option<DaclEntry>>>> {
    let entry = open(path, 0)?;
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `entry` stays open across the call; `dacl` points
    // into `descriptor`, a `LocalAlloc` buffer that `LocalBuffer` frees.
    let status = unsafe {
        GetSecurityInfo(
            entry.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut dacl,
            ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    let descriptor = LocalBuffer(descriptor);
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if dacl.is_null() {
        return Ok(None);
    }

    let mut info = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    // SAFETY: `dacl` is the system-validated ACL inside `descriptor`, which
    // lives to the end of this function; `info` is sized as declared.
    let ok = unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let entries = (0..info.AceCount)
        .map(|index| dacl_entry(dacl, index))
        .collect();
    drop(descriptor);
    Ok(Some(entries))
}

/// Copies entry `index` out of `dacl`, or `None` if `GetAce` refuses it.
fn dacl_entry(dacl: *const ACL, index: u32) -> Option<DaclEntry> {
    let mut ace: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: `dacl` is a valid ACL owned by the caller's descriptor and
    // `index` is below its `AceCount`.
    if unsafe { GetAce(dacl, index, &raw mut ace) } == 0 || ace.is_null() {
        return None;
    }
    // SAFETY: every ACE starts with `ACE_HEADER` followed by a `u32` mask,
    // and `GetAce` returned a pointer to a whole ACE inside the ACL.
    let (header, mask) = unsafe {
        let header = ace.cast::<ACE_HEADER>().read_unaligned();
        let mask = ace.cast::<ACCESS_ALLOWED_ACE>().read_unaligned().Mask;
        (header, mask)
    };
    let sid = (header.AceType <= LAST_PLAIN_ACE_TYPE)
        .then(|| {
            let sid_offset = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
            let room = usize::from(header.AceSize).checked_sub(sid_offset)?;
            // SAFETY: for the plain ACE types the SID starts at `SidStart`,
            // inside the ACE; `IsValidSid` checks its header before
            // `GetLengthSid` reads the length, and the copy is bounded by
            // both that length and the room the ACE header declares.
            unsafe {
                let sid = ace.cast::<u8>().add(sid_offset).cast::<core::ffi::c_void>();
                if IsValidSid(sid) == 0 {
                    return None;
                }
                let len = GetLengthSid(sid) as usize;
                (len <= room).then(|| std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec())
            }
        })
        .flatten();
    Some(DaclEntry {
        ace_type: header.AceType,
        mask,
        sid,
    })
}

/// Replaces the DACL of `path` with one allow entry per `(sid, mask)` pair,
/// in order.
///
/// The DACL is written unprotected, so the path keeps inheriting
/// from its parent. An empty list writes an empty DACL, which grants nothing.
///
/// # Errors
///
/// Returns `InvalidInput` when a SID is not exactly one well-formed SID,
/// and the Win32 error as an OS error when the ACL cannot be built or set.
pub fn write_allow_dacl(path: &Path, entries: &[(Vec<u8>, u32)]) -> io::Result<()> {
    let per_ace = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
    let mut size = size_of::<ACL>();
    for (sid, _) in entries {
        if !is_whole_sid(sid) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed SID in DACL entry",
            ));
        }
        size += per_ace + sid.len();
    }
    let size_u32 = u32::try_from(size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "DACL too large"))?;
    // `u32` storage keeps the ACL DWORD-aligned, as `InitializeAcl` requires.
    let mut buffer = vec![0u32; size.div_ceil(size_of::<u32>())];
    let acl = buffer.as_mut_ptr().cast::<ACL>();
    // SAFETY: `buffer` holds `size` bytes, aligned for `ACL`.
    if unsafe { InitializeAcl(acl, size_u32, ACL_REVISION) } == 0 {
        return Err(io::Error::last_os_error());
    }
    for (sid, mask) in entries {
        // SAFETY: `acl` was initialised with room for every entry, and
        // `is_whole_sid` checked that `sid` holds exactly one SID.
        if unsafe { AddAccessAllowedAce(acl, ACL_REVISION, *mask, sid.as_ptr().cast_mut().cast()) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
    }

    let entry = open(path, WRITE_DAC)?;
    // SAFETY: `entry` stays open across the call; `acl` points into `buffer`, which
    // outlives the call; the owner, group and SACL are not set.
    let status = unsafe {
        SetSecurityInfo(
            entry.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            acl,
            ptr::null(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

/// Whether `sid` is exactly one well-formed SID (WinNT.h `SID`: revision 1,
/// one to 15 sub-authorities, an 8-byte header and 4 bytes per
/// sub-authority), checked in Rust so no Win32 call reads past the slice.
fn is_whole_sid(sid: &[u8]) -> bool {
    match sid {
        [1, count @ 1..=15, ..] => sid.len() == 8 + 4 * usize::from(*count),
        _ => false,
    }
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
            GetSecurityDescriptorOwner(descriptor, &raw mut owner, &raw mut defaulted) != 0
                && GetSecurityDescriptorGroup(descriptor, &raw mut group, &raw mut defaulted) != 0
                && GetSecurityDescriptorDacl(
                    descriptor,
                    &raw mut dacl_present,
                    &raw mut dacl,
                    &raw mut defaulted,
                ) != 0
                && GetSecurityDescriptorSacl(
                    descriptor,
                    &raw mut sacl_present,
                    &raw mut sacl,
                    &raw mut defaulted,
                ) != 0
                && GetSecurityDescriptorControl(descriptor, &raw mut control, &raw mut revision)
                    != 0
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

    /// The access that writing the named components needs.
    fn access(&self) -> u32 {
        [
            (
                OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION,
                WRITE_OWNER,
            ),
            (DACL_SECURITY_INFORMATION, WRITE_DAC),
            (SACL_SECURITY_INFORMATION, ACCESS_SYSTEM_SECURITY),
        ]
        .into_iter()
        .filter(|(component, _)| self.info & component != 0)
        .fold(0, |access, (_, needed)| access | needed)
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

    /// Everyone, S-1-1-0.
    const EVERYONE: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];

    /// An allow entry written by `write_allow_dacl` reads back with its
    /// type, mask and SID intact (inherited entries may be listed too).
    #[test]
    fn write_allow_dacl_then_read_dacl_round_trips_an_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").expect("write");
        write_allow_dacl(&file, &[(EVERYONE.to_vec(), FILE_GENERIC_READ)]).expect("write dacl");
        let entries = read_dacl(&file).expect("read dacl").expect("a DACL");
        let expected = DaclEntry {
            ace_type: ACCESS_ALLOWED_ACE_TYPE,
            mask: FILE_GENERIC_READ,
            sid: Some(EVERYONE.to_vec()),
        };
        assert!(entries.contains(&Some(expected)), "{entries:?}");
    }

    /// A truncated SID is refused before any Win32 call reads it.
    #[test]
    fn write_allow_dacl_rejects_a_truncated_sid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").expect("write");
        let err = write_allow_dacl(&file, &[(EVERYONE[..11].to_vec(), FILE_GENERIC_READ)])
            .expect_err("truncated SID");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn whole_sid_check_matches_the_sub_authority_count() {
        assert!(is_whole_sid(&EVERYONE));
        assert!(!is_whole_sid(&EVERYONE[..11]));
        assert!(!is_whole_sid(&[EVERYONE.as_slice(), &[0]].concat()));
        assert!(!is_whole_sid(&[1, 0, 0, 0, 0, 0, 0, 1]));
        assert!(!is_whole_sid(&[2, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]));
    }

    #[test]
    fn read_dacl_of_a_missing_path_reports_the_os_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = read_dacl(&dir.path().join("missing")).expect_err("missing path");
        assert_eq!(err.raw_os_error(), Some(2));
    }

    #[test]
    fn write_rejects_an_invalid_string() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").expect("write");
        assert!(write_sddl(&file, "not-a-sddl-string").is_err());
    }

    /// A descriptor set through the handle is the one that the call by name
    /// gives, for a directory with contents, for a file, and with each of the
    /// inheritance flags.
    #[test]
    fn a_descriptor_by_handle_equals_the_one_by_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        for (at, dacl) in [
            "D:AI(A;OICI;FA;;;WD)(A;OICI;FR;;;BG)",
            "D:P(A;OICI;FA;;;WD)",
            "D:(A;;FA;;;WD)(A;;FR;;;BG)",
        ]
        .into_iter()
        .enumerate()
        {
            let seen = ["name", "handle"].map(|way| {
                let directory = temp.path().join(format!("{way}{at}"));
                std::fs::create_dir_all(directory.join("sub")).expect("sub");
                std::fs::write(directory.join("f"), b"x").expect("f");
                for entry in [directory.clone(), directory.join("f")] {
                    if way == "name" {
                        write_by_name(&entry, dacl);
                    } else {
                        write_sddl(&entry, dacl).expect("write");
                    }
                }
                [
                    directory.clone(),
                    directory.join("f"),
                    directory.join("sub"),
                ]
                .map(|entry| read_sddl(&entry).expect("read"))
            });
            assert_eq!(seen[0], seen[1], "{dacl}");
        }
    }

    /// `SetNamedSecurityInfoW` with the DACL of `sddl`.
    fn write_by_name(path: &Path, sddl: &str) {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::Authorization::SetNamedSecurityInfoW;
        let text: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: both texts end in NUL; `descriptor` receives a `LocalAlloc`
        // buffer, freed below, and the ACL points into it.
        let status = unsafe {
            let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                ptr::null_mut(),
            );
            assert_ne!(ok, 0, "{}", io::Error::last_os_error());
            let parts = DescriptorParts::of(descriptor).expect("parts");
            SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                parts.info,
                parts.owner,
                parts.group,
                parts.dacl,
                parts.sacl,
            )
        };
        drop(LocalBuffer(descriptor));
        assert_eq!(status, ERROR_SUCCESS);
    }

    /// The descriptor goes to the file in the held directory when a link took
    /// the name of that directory, and never through a link that leaves the
    /// destination.
    #[test]
    fn a_descriptor_does_not_leave_the_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        for directory in [&root.join("a"), &outside] {
            std::fs::create_dir_all(directory).expect("directory");
            std::fs::write(directory.join("f"), b"x").expect("f");
        }
        let before = [&outside, &outside.join("f")].map(|path| read_sddl(path).expect("read"));
        crate::confinement::set_entered_destination(&root).expect("enter");
        let file = root.join("a").join("f");
        read_sddl(&file).expect("hold a");
        std::fs::rename(root.join("a"), root.join("moved")).expect("move a");
        crate::win_symlink::create_directory_symlink_or_junction(&outside, &root.join("a"))
            .expect("link");
        write_sddl(&file, "D:P(A;;FA;;;WD)").expect("the file that was held");
        for error in [
            write_sddl(&root.join("a"), "D:P(A;;FA;;;WD)").expect_err("the link"),
            write_allow_dacl(&root.join("a"), &[(EVERYONE.to_vec(), FILE_GENERIC_READ)])
                .expect_err("the link"),
            read_sddl(&root.join("a")).expect_err("the link"),
            read_dacl(&root.join("a")).expect_err("the link"),
        ] {
            assert!(crate::is_symlink_refusal(&error), "{error}");
        }
        crate::confinement::clear_entered_destination();
        let moved = read_sddl(&root.join("moved").join("f")).expect("moved");
        assert!(moved.contains("(A;;FA;;;WD)"), "{moved}");
        let after = [&outside, &outside.join("f")].map(|path| read_sddl(path).expect("read"));
        assert_eq!(after, before);
    }
}
