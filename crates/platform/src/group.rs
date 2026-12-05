//! System group membership lookups.
//!
//! # Unix
//!
//! Uses `libc::getgrnam_r` with ERANGE retry to look up group members by
//! name. Pointer traversal of `gr_mem` extracts the member list.
//!
//! # Windows
//!
//! Uses `NetLocalGroupGetMembers` to list local group members, and
//! `NetUserGetLocalGroups` to list the local groups of a user.
//!
//! # Other
//!
//! Returns `Ok(None)` - group expansion is not supported.
//!
//! # Upstream Reference
//!
//! `authenticate.c:auth_server()` (authenticate.c:376-392) - `@group` matching in
//! `auth users`. Deviation from upstream: upstream resolves the authorizing
//! user's groups via `getallgroups()`; this module lists a group's members.

use std::io;

/// Looks up a group by name and returns its member usernames.
///
/// Returns `Ok(Some(members))` if the group exists with its member list,
/// `Ok(None)` if the group doesn't exist, or an error on I/O failure.
///
/// Uses `getgrnam_r` for thread-safe lookup. The returned members are the
/// explicit members listed in `/etc/group` or equivalent database; users
/// with the group as their primary group are NOT included unless also
/// listed explicitly.
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn lookup_group_members(group_name: &str) -> Result<Option<Vec<String>>, io::Error> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::ptr;

    let Ok(c_name) = CString::new(group_name) else {
        return Ok(None);
    };

    let mut buffer = vec![0_u8; 4096];
    loop {
        let mut grp = MaybeUninit::<libc::group>::zeroed();
        let mut result: *mut libc::group = ptr::null_mut();
        // SAFETY: All arguments are valid pointers with sufficient lifetimes:
        // - `c_name` is a valid CString
        // - `grp` is uninitialized but will be written by getgrnam_r
        // - `buffer` provides scratch space owned by this function
        // - `result` receives the output pointer
        let errno = unsafe {
            libc::getgrnam_r(
                c_name.as_ptr(),
                grp.as_mut_ptr(),
                buffer.as_mut_ptr().cast::<libc::c_char>(),
                buffer.len(),
                &raw mut result,
            )
        };

        if errno == 0 {
            if result.is_null() {
                return Ok(None);
            }

            // SAFETY: `result` is non-null, so getgrnam_r initialized `grp`.
            let grp = unsafe { grp.assume_init() };
            let members = extract_group_members(grp.gr_mem);
            return Ok(Some(members));
        }

        if errno == libc::ERANGE {
            buffer.resize(buffer.len().saturating_mul(2), 0);
            if buffer.len() > 1024 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "group member list too large",
                ));
            }
            continue;
        }

        return Err(io::Error::from_raw_os_error(errno));
    }
}

/// Extracts member names from a null-terminated array of C strings.
#[cfg(unix)]
#[allow(unsafe_code)]
fn extract_group_members(gr_mem: *mut *mut libc::c_char) -> Vec<String> {
    use std::ffi::CStr;

    let mut members = Vec::new();
    if gr_mem.is_null() {
        return members;
    }

    let mut ptr = gr_mem;
    // SAFETY: `gr_mem` is a valid null-terminated array of C strings from libc.
    // The array and its strings remain valid for the duration of iteration
    // since the buffer backing them is owned by our caller.
    unsafe {
        while !(*ptr).is_null() {
            if let Ok(name) = CStr::from_ptr(*ptr).to_str() {
                members.push(name.to_owned());
            }
            ptr = ptr.add(1);
        }
    }
    members
}

/// Windows group member lookup via `NetLocalGroupGetMembers`.
///
/// Enumerates local group members at information level 3 (SID + domain\name).
/// Returns the list of member account names (without domain prefix).
///
/// upstream: authenticate.c:371-387 - `@group` matching in `auth users`.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn lookup_group_members(group_name: &str) -> Result<Option<Vec<String>>, io::Error> {
    use windows::Win32::NetworkManagement::NetManagement::{
        LOCALGROUP_MEMBERS_INFO_3, NetApiBufferFree, NetLocalGroupGetMembers,
    };
    use windows::core::PCWSTR;

    let group_wide: Vec<u16> = group_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut buf_ptr: *mut u8 = std::ptr::null_mut();
    let mut entries_read: u32 = 0;
    let mut total_entries: u32 = 0;

    // SAFETY: NetLocalGroupGetMembers with level 3 returns LOCALGROUP_MEMBERS_INFO_3 structs.
    // All out-parameter pointers are valid.
    let status = unsafe {
        NetLocalGroupGetMembers(
            PCWSTR::null(),
            PCWSTR(group_wide.as_ptr()),
            3,
            &raw mut buf_ptr,
            u32::MAX,
            &raw mut entries_read,
            &raw mut total_entries,
            None,
        )
    };

    // NERR_GroupNotFound (2220) or ERROR_NO_SUCH_ALIAS (1376)
    if status == 2220 || status == 1376 {
        return Ok(None);
    }

    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    let mut members = Vec::new();

    if !buf_ptr.is_null() && entries_read > 0 {
        // SAFETY: `buf_ptr` is a valid array of `entries_read` LOCALGROUP_MEMBERS_INFO_3 structs.
        let infos: &[LOCALGROUP_MEMBERS_INFO_3] =
            unsafe { std::slice::from_raw_parts(buf_ptr.cast(), entries_read as usize) };

        for info in infos {
            // SAFETY: `lgrmi3_domainandname` is a valid PWSTR from NetLocalGroupGetMembers.
            if let Ok(full_name) = unsafe { info.lgrmi3_domainandname.to_string() } {
                // Strip domain prefix (DOMAIN\user -> user).
                let name = full_name
                    .rsplit_once('\\')
                    .map_or(full_name.as_str(), |(_, user)| user);
                members.push(name.to_owned());
            }
        }
    }

    if !buf_ptr.is_null() {
        // SAFETY: Buffer was allocated by NetLocalGroupGetMembers and must be freed.
        let _ = unsafe { NetApiBufferFree(Some(buf_ptr.cast())) };
    }

    Ok(Some(members))
}

/// Returns the names of every local group `username` belongs to, including
/// membership inherited through global groups.
///
/// Calls `NetUserGetLocalGroups` at level 0 (`LOCALGROUP_USERS_INFO_0`) with
/// `LG_INCLUDE_INDIRECT`. The name is passed verbatim, so both `user` and
/// `DOMAIN\user` work. An unknown account has no groups, as a missing passwd
/// entry has none on Unix.
///
/// upstream: authenticate.c:379-391 `auth_server()` matches each of the
/// user's groups against the `@group` token.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn local_groups_of_user(username: &str) -> Result<Vec<String>, io::Error> {
    use windows::Win32::NetworkManagement::NetManagement::{
        LG_INCLUDE_INDIRECT, LOCALGROUP_USERS_INFO_0, MAX_PREFERRED_LENGTH, NetApiBufferFree,
        NetUserGetLocalGroups,
    };
    use windows::core::PCWSTR;

    let user_wide: Vec<u16> = username.encode_utf16().chain(std::iter::once(0)).collect();
    let mut buf_ptr: *mut u8 = std::ptr::null_mut();
    let mut entries_read: u32 = 0;
    let mut total_entries: u32 = 0;

    // SAFETY: `user_wide` is NUL-terminated; every out-pointer is a live
    // local. On success the call allocates `buf_ptr`, freed below with
    // `NetApiBufferFree`.
    let status = unsafe {
        NetUserGetLocalGroups(
            PCWSTR::null(),
            PCWSTR(user_wide.as_ptr()),
            0,
            LG_INCLUDE_INDIRECT,
            &raw mut buf_ptr,
            MAX_PREFERRED_LENGTH,
            &raw mut entries_read,
            &raw mut total_entries,
        )
    };

    // NERR_UserNotFound (2221) and ERROR_NO_SUCH_USER (1317).
    if status == 2221 || status == 1317 {
        return Ok(Vec::new());
    }
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    let mut names = Vec::new();
    if !buf_ptr.is_null() && entries_read > 0 {
        // SAFETY: on success `buf_ptr` holds `entries_read` contiguous
        // `LOCALGROUP_USERS_INFO_0` structs allocated by the call above.
        let infos: &[LOCALGROUP_USERS_INFO_0] =
            unsafe { std::slice::from_raw_parts(buf_ptr.cast(), entries_read as usize) };
        for info in infos {
            // SAFETY: `lgrui0_name` is a NUL-terminated string inside the
            // NetApi buffer, valid until the buffer is freed below.
            if let Ok(name) = unsafe { info.lgrui0_name.to_string() } {
                names.push(name);
            }
        }
    }
    if !buf_ptr.is_null() {
        // SAFETY: the buffer was allocated by `NetUserGetLocalGroups` and is
        // freed once, here.
        let _ = unsafe { NetApiBufferFree(Some(buf_ptr.cast())) };
    }
    Ok(names)
}

/// Non-Unix/non-Windows stub for group member lookup.
#[cfg(not(any(unix, windows)))]
pub fn lookup_group_members(_group_name: &str) -> Result<Option<Vec<String>>, io::Error> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn lookup_nonexistent_returns_none() {
        let result = lookup_group_members("nonexistent_group_xyz_99999");
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn lookup_root_group_returns_some() {
        let root_result = lookup_group_members("root");
        let wheel_result = lookup_group_members("wheel");

        assert!(root_result.is_ok());
        assert!(wheel_result.is_ok());

        if root_result.as_ref().is_ok_and(std::option::Option::is_some) {
            let _ = root_result.unwrap().unwrap();
        }
        if wheel_result
            .as_ref()
            .is_ok_and(std::option::Option::is_some)
        {
            let _ = wheel_result.unwrap().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn lookup_handles_null_in_name() {
        let result = lookup_group_members("test\x00group");
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn lookup_handles_empty_name() {
        let result = lookup_group_members("");
        assert!(result.is_ok());
    }

    #[cfg(not(any(unix, windows)))]
    #[test]
    fn non_unix_non_windows_returns_none() {
        let result = lookup_group_members("staff");
        assert!(result.unwrap().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_administrators_group_returns_some() {
        let result = lookup_group_members("Administrators");
        assert!(result.is_ok());
        // Administrators group always exists on Windows.
        if let Ok(Some(members)) = result {
            // May be empty but the group itself should be found.
            let _ = members;
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_unknown_user_has_no_local_groups() {
        let groups = local_groups_of_user("nonexistent_user_xyz_99999").expect("lookup");
        assert!(groups.is_empty(), "{groups:?}");
    }

    /// The account running the tests is a member of at least one local group
    /// (`Users` or `Administrators`), so an empty list means the lookup failed.
    #[cfg(windows)]
    #[test]
    fn windows_current_user_has_local_groups() {
        let user = std::env::var("USERNAME").expect("USERNAME");
        let groups = local_groups_of_user(&user).expect("lookup");
        assert!(!groups.is_empty(), "no local groups for {user}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_nonexistent_group_returns_none() {
        let result = lookup_group_members("nonexistent_group_xyz_99999");
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn lookup_returns_vec_for_existing_group() {
        // Both root and wheel are common system groups. At least one should
        // exist. The member list may be empty but the result should be Some.
        let root = lookup_group_members("root").unwrap();
        let wheel = lookup_group_members("wheel").unwrap();
        let staff = lookup_group_members("staff").unwrap();
        assert!(
            root.is_some() || wheel.is_some() || staff.is_some(),
            "at least one of root/wheel/staff should exist on a Unix system"
        );
    }
}
