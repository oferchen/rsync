//! The right to create symbolic links, switched on for one call.
//!
//! An administrator holds `SeCreateSymbolicLinkPrivilege` but it is off in the
//! token. `CreateSymbolicLinkW` switches it on by itself; a link that is made
//! through a handle needs it on in the thread. No upstream counterpart: Cygwin
//! makes the link for rsync.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{ERROR_NO_TOKEN, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_CREATE_SYMBOLIC_LINK_NAME, SE_PRIVILEGE_ENABLED, SecurityImpersonation, TOKEN_ACCESS_MASK,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_PRIVILEGES, TOKEN_QUERY,
    TokenImpersonation,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken, SetThreadToken,
};
use windows::core::{HRESULT, PCWSTR, Result};

/// Runs `action` with the privilege on in this thread, if the user holds it.
///
/// The token of the process is not changed. A token the thread already has is
/// kept: the privilege is switched on in a copy, and the same token is put back
/// afterwards, also when `action` panics. Without the privilege, or when the
/// copy cannot be made, `action` runs as the thread is, so its own error is the
/// one the caller sees.
pub fn with_symlink_privilege<T>(action: impl FnOnce() -> T) -> T {
    let _restore = switch_on().ok();
    action()
}

/// Puts the token back that the thread had before; `None` is no token.
struct Restore(Option<OwnedHandle>);

impl Drop for Restore {
    fn drop(&mut self) {
        // Going on with the wrong token could give the thread more rights than
        // its owner chose.
        if set_thread_token(self.0.as_ref()).is_err() {
            std::process::abort();
        }
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

#[allow(unsafe_code)]
fn set_thread_token(token: Option<&OwnedHandle>) -> Result<()> {
    // SAFETY: no thread handle means the current thread, and `token` is
    // borrowed open for the call. `windows` has no safe form of these calls.
    unsafe { SetThreadToken(None, token.map(raw)) }
}

/// The token of the thread itself, or `None` when it uses the process token.
#[allow(unsafe_code)]
fn thread_token(access: TOKEN_ACCESS_MASK) -> Result<Option<OwnedHandle>> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo handle of this thread needs no closing and `token` is
    // a live local. `true` opens the token with the rights of the process, as
    // the impersonated user may not be allowed to.
    match unsafe { OpenThreadToken(GetCurrentThread(), access, true, &raw mut token) } {
        // SAFETY: the call succeeded, so `token` is open and has no other owner.
        Ok(()) => Ok(Some(unsafe { OwnedHandle::from_raw_handle(token.0) })),
        Err(error) if error.code() == HRESULT::from(ERROR_NO_TOKEN) => Ok(None),
        Err(error) => Err(error),
    }
}

#[allow(unsafe_code)]
fn switch_on() -> Result<Restore> {
    let before = thread_token(TOKEN_DUPLICATE | TOKEN_IMPERSONATE)?;
    let mut opened = HANDLE::default();
    let process;
    let source = match &before {
        Some(token) => token,
        None => {
            // SAFETY: the pseudo handle needs no closing; `opened` is a live
            // local, and owned from here on because the call succeeded.
            process = unsafe {
                OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &raw mut opened)?;
                OwnedHandle::from_raw_handle(opened.0)
            };
            &process
        }
    };
    let mut copied = HANDLE::default();
    // SAFETY: `source` is borrowed open with TOKEN_DUPLICATE; `copied` is a live
    // local, and owned from here on because the call succeeded.
    let copy = unsafe {
        DuplicateTokenEx(
            raw(source),
            TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES | TOKEN_IMPERSONATE,
            None,
            SecurityImpersonation,
            TokenImpersonation,
            &raw mut copied,
        )?;
        OwnedHandle::from_raw_handle(copied.0)
    };
    let mut luid = LUID::default();
    // SAFETY: the name is a static NUL-terminated string, `luid` a live local.
    unsafe {
        LookupPrivilegeValueW(PCWSTR::null(), SE_CREATE_SYMBOLIC_LINK_NAME, &raw mut luid)?;
    }
    let on = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // A user who does not hold the privilege gets no error here; the link is
    // then refused as before.
    // SAFETY: `copy` is open with TOKEN_ADJUST_PRIVILEGES and `on` holds the one
    // entry it counts; the previous state is not asked for.
    unsafe { AdjustTokenPrivileges(raw(&copy), false, Some(&raw const on), 0, None, None)? };
    set_thread_token(Some(&copy))?;
    Ok(Restore(before))
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use windows::Win32::Security::{
        CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, GetTokenInformation, ImpersonateLoggedOnUser,
        PRIVILEGE_SET, PrivilegeCheck, TOKEN_ALL_ACCESS, TOKEN_STATISTICS, TokenStatistics,
    };
    use windows::core::BOOL;

    /// The identity of the thread's own token, and whether the privilege is on
    /// in it. `None` when the thread has no token.
    fn state() -> Option<(LUID, bool)> {
        let token = thread_token(TOKEN_QUERY).expect("thread token")?;
        let mut found = TOKEN_STATISTICS::default();
        let mut length = 0;
        let mut luid = LUID::default();
        let mut on = BOOL(0);
        // SAFETY: the token is open for queries and every pointer addresses a
        // live local of the type and size that is passed.
        unsafe {
            GetTokenInformation(
                raw(&token),
                TokenStatistics,
                Some((&raw mut found).cast()),
                size_of::<TOKEN_STATISTICS>() as u32,
                &raw mut length,
            )
            .expect("statistics");
            LookupPrivilegeValueW(PCWSTR::null(), SE_CREATE_SYMBOLIC_LINK_NAME, &raw mut luid)
                .expect("name");
            let mut asked = PRIVILEGE_SET {
                PrivilegeCount: 1,
                Control: 1,
                Privilege: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            PrivilegeCheck(raw(&token), &raw mut asked, &raw mut on).expect("check");
        }
        Some((found.TokenId, on.as_bool()))
    }

    /// Gives the thread a token without any privilege.
    fn impersonate_without_privileges() {
        let mut process = HANDLE::default();
        let mut limited = HANDLE::default();
        // SAFETY: live locals; both handles are owned right after the calls.
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &raw mut process)
                .expect("process token");
            let process = OwnedHandle::from_raw_handle(process.0);
            CreateRestrictedToken(
                raw(&process),
                DISABLE_MAX_PRIVILEGE,
                None,
                None,
                None,
                &raw mut limited,
            )
            .expect("limited token");
            let limited = OwnedHandle::from_raw_handle(limited.0);
            ImpersonateLoggedOnUser(raw(&limited)).expect("impersonate");
        }
    }

    /// Needs an administrator, as the CI user is; it fails for anyone else.
    #[test]
    fn the_privilege_is_on_for_the_action_only() {
        assert_eq!(state(), None);
        let during = with_symlink_privilege(state).expect("a token during the action");
        assert!(during.1, "the privilege is on");
        assert_eq!(state(), None, "after success");
        let failed: std::result::Result<(), ()> = with_symlink_privilege(|| Err(()));
        assert!(failed.is_err());
        assert_eq!(state(), None, "after a failure");
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            with_symlink_privilege(|| panic!("in the action"))
        }));
        assert!(panicked.is_err());
        assert_eq!(state(), None, "after a panic");
    }

    /// The thread must end with the token it had, not with none, and a user
    /// without the privilege must not get it.
    #[test]
    fn a_token_the_thread_has_is_put_back() {
        impersonate_without_privileges();
        let before = state().expect("a token");
        assert!(!before.1);
        let during = with_symlink_privilege(state).expect("a token during the action");
        assert_ne!(
            during.0, before.0,
            "a copy is changed, not the token itself"
        );
        assert!(!during.1, "the user does not hold the privilege");
        assert_eq!(state(), Some(before));
        set_thread_token(None).expect("end the impersonation");
    }
}
