//! Windows account name to RID resolution, and the `getaddrinfo` hint the
//! daemon's host-name checks pass on every platform.
//!
//! # Windows
//!
//! Uses `LookupAccountNameW` and `LookupAccountSidW` to convert between
//! Windows account names, SIDs and relative identifiers (RIDs).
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
/// non-Windows platforms, if the account cannot be found, or if it is not
/// a user account.
#[cfg(windows)]
pub fn name_to_rid(name: &str) -> Option<u32> {
    let (sid, sid_type) = lookup_account_name(name)?;
    if sid_type != windows::Win32::Security::SidTypeUser {
        return None;
    }
    sid_rid(&sid)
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
            &raw mut buf_ptr,
            u32::MAX,
            &raw mut entries_read,
            &raw mut total_entries,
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
pub fn lookup_account_info(name: &str) -> Option<(u32, bool)> {
    let (sid, sid_type) = lookup_account_name(name)?;
    Some((sid_rid(&sid)?, is_group_type(sid_type)))
}

/// Non-Windows stub - always returns `None`.
#[cfg(not(windows))]
pub fn lookup_account_info(_name: &str) -> Option<(u32, bool)> {
    None
}

/// Resolves a Windows account name to its SID, as self-relative bytes.
///
/// Returns `None` on non-Windows platforms or if the account cannot be found.
#[cfg(windows)]
pub fn account_sid(name: &str) -> Option<Vec<u8>> {
    lookup_account_name(name).map(|(sid, _)| sid)
}

/// Non-Windows stub - always returns `None`.
#[cfg(not(windows))]
pub fn account_sid(_name: &str) -> Option<Vec<u8>> {
    None
}

/// Resolves a SID to `(rid, is_group, account name)`.
///
/// Returns `None` for malformed SID bytes, a SID with no account on this
/// host, or on non-Windows platforms.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn sid_account(sid: &[u8]) -> Option<(u32, bool, String)> {
    use windows::Win32::Security::{LookupAccountSidW, PSID, SID_NAME_USE};
    use windows::core::{PCWSTR, PWSTR};

    let rid = sid_rid(sid)?;
    let psid = PSID(sid.as_ptr().cast_mut().cast());
    let mut name_len: u32 = 0;
    let mut domain_len: u32 = 0;
    let mut sid_type = SID_NAME_USE::default();
    // SAFETY: `sid_rid` checked that `sid` holds a complete SID, so the call
    // reads only inside it; null buffers with zero sizes ask for the sizes.
    let _ = unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            psid,
            None,
            &raw mut name_len,
            None,
            &raw mut domain_len,
            &raw mut sid_type,
        )
    };
    if name_len == 0 {
        return None;
    }
    let mut name = vec![0u16; name_len as usize];
    let mut domain = vec![0u16; domain_len.max(1) as usize];
    // SAFETY: both buffers are sized from the first call, and their lengths
    // travel in `name_len` and `domain_len`.
    unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            psid,
            Some(PWSTR(name.as_mut_ptr())),
            &raw mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &raw mut domain_len,
            &raw mut sid_type,
        )
    }
    .ok()?;
    name.truncate(name_len as usize);
    Some((
        rid,
        is_group_type(sid_type),
        String::from_utf16_lossy(&name),
    ))
}

/// Non-Windows stub - always returns `None`.
#[cfg(not(windows))]
pub fn sid_account(_sid: &[u8]) -> Option<(u32, bool, String)> {
    None
}

/// Looks up `name` with `LookupAccountNameW`, returning its SID bytes and
/// account type.
#[cfg(windows)]
#[allow(unsafe_code)]
fn lookup_account_name(name: &str) -> Option<(Vec<u8>, windows::Win32::Security::SID_NAME_USE)> {
    use windows::Win32::Security::{LookupAccountNameW, PSID, SID_NAME_USE};
    use windows::core::{PCWSTR, PWSTR};

    let name_wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sid_size: u32 = 0;
    let mut domain_size: u32 = 0;
    let mut sid_type = SID_NAME_USE::default();
    // SAFETY: `name_wide` is NUL-terminated; null buffers with zero sizes ask
    // for the required sizes, the documented first call.
    let _ = unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name_wide.as_ptr()),
            None,
            &raw mut sid_size,
            None,
            &raw mut domain_size,
            &raw mut sid_type,
        )
    };
    if sid_size == 0 {
        return None;
    }
    let mut sid = vec![0u8; sid_size as usize];
    let mut domain = vec![0u16; domain_size.max(1) as usize];
    // SAFETY: both buffers are sized from the first call, and their lengths
    // travel in `sid_size` and `domain_size`.
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name_wide.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &raw mut sid_size,
            Some(PWSTR(domain.as_mut_ptr())),
            &raw mut domain_size,
            &raw mut sid_type,
        )
    }
    .ok()?;
    sid.truncate(sid_size as usize);
    Some((sid, sid_type))
}

/// Whether an account type names a group rather than a user.
#[cfg(windows)]
fn is_group_type(sid_type: windows::Win32::Security::SID_NAME_USE) -> bool {
    use windows::Win32::Security::{SidTypeAlias, SidTypeGroup, SidTypeWellKnownGroup};
    sid_type == SidTypeGroup || sid_type == SidTypeAlias || sid_type == SidTypeWellKnownGroup
}

/// Returns the RID (last sub-authority) of a self-relative SID, or `None`
/// when the bytes are not exactly one well-formed SID.
///
/// Layout (WinNT.h `SID`): revision 1, sub-authority count (at most 15),
/// 6-byte identifier authority, then `count` little-endian `u32`
/// sub-authorities.
#[cfg(any(windows, test))]
fn sid_rid(sid: &[u8]) -> Option<u32> {
    const HEADER: usize = 8;
    const MAX_SUB_AUTHORITIES: usize = 15;
    let (&[revision, count], _) = sid.split_first_chunk::<2>()?;
    let count = usize::from(count);
    if revision != 1 || count == 0 || count > MAX_SUB_AUTHORITIES || sid.len() != HEADER + 4 * count
    {
        return None;
    }
    let last = sid[sid.len() - 4..].try_into().ok()?;
    Some(u32::from_le_bytes(last))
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
        assert!(account_sid("Administrator").is_none());
        assert!(sid_account(&EVERYONE).is_none());
    }

    /// Everyone, S-1-1-0: a well-known SID present on every Windows host.
    const EVERYONE: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];

    /// The RID is the last sub-authority; any byte string that is not
    /// exactly one SID yields `None` rather than a read past its end.
    #[test]
    fn sid_rid_reads_the_last_sub_authority_of_a_whole_sid() {
        assert_eq!(sid_rid(&EVERYONE), Some(0));
        let mut domain_user = vec![1, 5, 0, 0, 0, 0, 0, 5];
        for sub in [21u32, 1, 2, 3, 1001] {
            domain_user.extend_from_slice(&sub.to_le_bytes());
        }
        assert_eq!(sid_rid(&domain_user), Some(1001));
        assert_eq!(sid_rid(&domain_user[..domain_user.len() - 1]), None);
        assert_eq!(sid_rid(&[domain_user.as_slice(), &[0]].concat()), None);
        assert_eq!(sid_rid(&[1, 0, 0, 0, 0, 0, 0, 1]), None);
        assert_eq!(sid_rid(&[2, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]), None);
        assert_eq!(sid_rid(&[]), None);
    }

    /// Everyone resolves to a well-known group, and its name maps back to
    /// the same SID bytes (the name itself is localised, so it is not
    /// compared).
    #[cfg(windows)]
    #[test]
    fn everyone_sid_round_trips_through_its_account_name() {
        let (rid, is_group, name) = sid_account(&EVERYONE).expect("Everyone resolves");
        assert_eq!(rid, 0);
        assert!(is_group);
        assert_eq!(account_sid(&name).as_deref(), Some(EVERYONE.as_slice()));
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
