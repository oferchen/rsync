//! Windows account name to RID resolution, and the `getaddrinfo` hint the
//! daemon's host-name checks pass on every platform.
//!
//! # Windows
//!
//! Uses `LookupAccountNameW` and `GetSidSubAuthority` to convert between
//! Windows account names and their relative identifiers (RIDs).
//!
//! # Other
//!
//! Returns `None` - name resolution is not applicable.
//!
//! # Upstream Reference
//!
//! `uidlist.c:uid_to_user()` / `user_to_uid()` - uid/gid to name mapping.
//! Deviation from upstream: upstream has no Windows build; this module maps
//! numeric ids to Windows account RIDs.

/// Resolves a Windows account name to its relative identifier (RID).
///
/// Accepts `DOMAIN\user` or plain `user` format. Returns `None` on
/// non-Windows platforms or if the account cannot be found.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn name_to_rid(name: &str) -> Option<u32> {
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, LookupAccountNameW, PSID, SID_NAME_USE,
        SidTypeUser,
    };
    use windows::core::PCWSTR;

    let name_wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();

    let mut sid_size: u32 = 0;
    let mut domain_size: u32 = 0;
    let mut sid_type = SID_NAME_USE::default();

    // First call to determine buffer sizes.
    // SAFETY: Passing null buffers with zero sizes to get required sizes is
    // the documented usage pattern for LookupAccountNameW.
    unsafe {
        let _ = LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name_wide.as_ptr()),
            None,
            &mut sid_size,
            None,
            &mut domain_size,
            &mut sid_type,
        );
    }

    if sid_size == 0 {
        return None;
    }

    let mut sid_buf = vec![0_u8; sid_size as usize];
    let mut domain_buf = vec![0_u16; domain_size as usize];

    // SAFETY: `sid_buf` and `domain_buf` are correctly sized from the first call.
    // `sid_type` receives the account type classification.
    let ok = unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name_wide.as_ptr()),
            Some(PSID(sid_buf.as_mut_ptr().cast())),
            &mut sid_size,
            Some(windows::core::PWSTR(domain_buf.as_mut_ptr())),
            &mut domain_size,
            &mut sid_type,
        )
    };

    if ok.is_err() || sid_type != SidTypeUser {
        return None;
    }

    let psid = PSID(sid_buf.as_ptr() as *mut _);

    // SAFETY: `psid` is a valid SID populated by LookupAccountNameW.
    // GetSidSubAuthorityCount returns a pointer to the sub-authority count byte.
    let sub_count = unsafe { *GetSidSubAuthorityCount(psid) };
    if sub_count == 0 {
        return None;
    }

    // SAFETY: The sub-authority index is valid (count - 1). The returned pointer
    // points into the SID buffer which is still alive.
    let rid = unsafe { *GetSidSubAuthority(psid, (sub_count - 1) as u32) };
    Some(rid)
}

/// Non-Windows stub - always returns `None`.
#[cfg(not(windows))]
pub fn name_to_rid(_name: &str) -> Option<u32> {
    None
}

/// Resolves a Windows RID back to its account name.
///
/// Enumerates local user accounts via `NetUserEnum` and matches by RID.
/// Returns `None` on non-Windows platforms or if no account matches.
///
/// upstream: uidlist.c `uid_to_user()` / `gid_to_group()` - reverse id-to-name lookup.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn rid_to_account_name(rid: u32) -> Option<String> {
    use windows::Win32::NetworkManagement::NetManagement::{
        FILTER_NORMAL_ACCOUNT, NetApiBufferFree, NetUserEnum, USER_INFO_0,
    };
    use windows::core::PCWSTR;

    let mut buf_ptr: *mut u8 = std::ptr::null_mut();
    let mut entries_read: u32 = 0;
    let mut total_entries: u32 = 0;

    // SAFETY: NetUserEnum with level 0 returns an array of USER_INFO_0 structs.
    // All out-parameter pointers are valid.
    let status = unsafe {
        NetUserEnum(
            PCWSTR::null(),
            0,
            FILTER_NORMAL_ACCOUNT,
            &mut buf_ptr,
            u32::MAX,
            &mut entries_read,
            &mut total_entries,
            None,
        )
    };

    if status != 0 {
        return None;
    }

    let result = if !buf_ptr.is_null() && entries_read > 0 {
        // SAFETY: `buf_ptr` is a valid array of `entries_read` USER_INFO_0 structs
        // allocated by NetUserEnum.
        let users: &[USER_INFO_0] =
            unsafe { std::slice::from_raw_parts(buf_ptr.cast(), entries_read as usize) };

        let mut found = None;
        for user in users {
            // SAFETY: `usri0_name` is a valid PWSTR from NetUserEnum.
            if let Ok(name) = unsafe { user.usri0_name.to_string() }
                && name_to_rid(&name) == Some(rid)
            {
                found = Some(name);
                break;
            }
        }
        found
    } else {
        None
    };

    if !buf_ptr.is_null() {
        // SAFETY: Buffer was allocated by NetUserEnum and must be freed.
        let _ = unsafe { NetApiBufferFree(Some(buf_ptr.cast())) };
    }

    result
}

/// Non-Windows stub - always returns `None`.
#[cfg(not(windows))]
pub fn rid_to_account_name(_rid: u32) -> Option<String> {
    None
}

/// Resolves a Windows account name and returns both the RID and account type.
///
/// Returns `(rid, is_group)` where `is_group` is `true` for group/alias accounts.
/// Accepts `DOMAIN\name` or plain `name` format.
///
/// upstream: uidlist.c `user_to_uid()` / `group_to_gid()` - name-to-id lookup.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn lookup_account_info(name: &str) -> Option<(u32, bool)> {
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, LookupAccountNameW, PSID, SID_NAME_USE,
        SidTypeAlias, SidTypeGroup, SidTypeWellKnownGroup,
    };
    use windows::core::PCWSTR;

    let name_wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();

    let mut sid_size: u32 = 0;
    let mut domain_size: u32 = 0;
    let mut sid_type = SID_NAME_USE::default();

    // SAFETY: Passing null buffers with zero sizes to get required sizes.
    unsafe {
        let _ = LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name_wide.as_ptr()),
            None,
            &mut sid_size,
            None,
            &mut domain_size,
            &mut sid_type,
        );
    }

    if sid_size == 0 {
        return None;
    }

    let mut sid_buf = vec![0_u8; sid_size as usize];
    let mut domain_buf = vec![0_u16; domain_size as usize];

    // SAFETY: Buffers are correctly sized from the first call.
    let ok = unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name_wide.as_ptr()),
            Some(PSID(sid_buf.as_mut_ptr().cast())),
            &mut sid_size,
            Some(windows::core::PWSTR(domain_buf.as_mut_ptr())),
            &mut domain_size,
            &mut sid_type,
        )
    };

    if ok.is_err() {
        return None;
    }

    let psid = PSID(sid_buf.as_ptr() as *mut _);

    // SAFETY: `psid` is a valid SID from LookupAccountNameW.
    let sub_count = unsafe { *GetSidSubAuthorityCount(psid) };
    if sub_count == 0 {
        return None;
    }

    // SAFETY: Valid sub-authority index.
    let rid = unsafe { *GetSidSubAuthority(psid, (sub_count - 1) as u32) };
    let is_group =
        sid_type == SidTypeGroup || sid_type == SidTypeAlias || sid_type == SidTypeWellKnownGroup;

    Some((rid, is_group))
}

/// Non-Windows stub - always returns `None`.
#[cfg(not(windows))]
pub fn lookup_account_info(_name: &str) -> Option<(u32, bool)> {
    None
}

/// The C library's `getaddrinfo` `AI_NUMERICHOST` hint: accept only a
/// numeric address, never a name to resolve.
///
/// upstream: clientname.c:116-123 `client_name()` passes it with
/// `SOCK_STREAM` to check a peer string is a numeric address.
#[cfg(not(windows))]
pub const AI_NUMERICHOST: i32 = libc::AI_NUMERICHOST;

/// WinSock's `AI_NUMERICHOST` hint (4, as in POSIX).
#[cfg(windows)]
pub const AI_NUMERICHOST: i32 = windows::Win32::Networking::WinSock::AI_NUMERICHOST as i32;

#[cfg(test)]
mod tests {
    use super::*;

    /// POSIX and WinSock both define the hint as 4; a different value would
    /// make getaddrinfo resolve names the daemon means to reject.
    #[test]
    fn numeric_host_hint_is_the_portable_value() {
        assert_eq!(AI_NUMERICHOST, 4);
    }

    #[test]
    fn nonexistent_account_returns_none() {
        assert!(name_to_rid("nonexistent_user_xyz_99999").is_none());
    }

    #[test]
    fn empty_name_returns_none() {
        assert!(name_to_rid("").is_none());
    }

    #[test]
    fn rid_to_account_name_nonexistent_returns_none() {
        assert!(rid_to_account_name(999_999_999).is_none());
    }

    #[test]
    fn lookup_account_info_nonexistent_returns_none() {
        assert!(lookup_account_info("nonexistent_user_xyz_99999").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn lookup_account_info_empty_returns_none() {
        assert!(lookup_account_info("").is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_stubs_return_none() {
        assert!(name_to_rid("Administrator").is_none());
        assert!(rid_to_account_name(500).is_none());
        assert!(lookup_account_info("Administrator").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn administrator_resolves_to_rid_500() {
        // The built-in Administrator account always has RID 500.
        if let Some(rid) = name_to_rid("Administrator") {
            assert_eq!(rid, 500);
        }
    }

    #[cfg(windows)]
    #[test]
    fn rid_500_resolves_to_administrator() {
        // RID 500 always maps to the built-in administrator account, but the
        // display name varies on localized Windows installs and renamed admin
        // accounts. Only assert that the lookup returns a non-empty name.
        if let Some(name) = rid_to_account_name(500) {
            assert!(!name.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn lookup_account_info_user_returns_non_group() {
        if let Some((rid, is_group)) = lookup_account_info("Administrator") {
            assert_eq!(rid, 500);
            assert!(!is_group);
        }
    }

    #[cfg(windows)]
    #[test]
    fn lookup_account_info_group_returns_is_group() {
        // "Administrators" is a built-in alias group.
        if let Some((_rid, is_group)) = lookup_account_info("Administrators") {
            assert!(is_group);
        }
    }
}
