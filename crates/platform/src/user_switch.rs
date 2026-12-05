//! Permanent identity switch for `--copy-as=USER[:GROUP]`.
//!
//! # Unix
//!
//! `become_user` runs upstream's sequence: `setgid`, `setgroups` with the
//! single gid, then `initgroups` when a login name is given, then `setuid` and
//! `seteuid`. `setuid` also sets the saved uid, so the process cannot regain
//! root afterwards. A failure names the call the way upstream's message does.
//!
//! # Windows
//!
//! There is no password-less identity switch. `holds_impersonate_privilege`
//! reports whether the process token could impersonate, so the caller can
//! refuse with an accurate message.
//!
//! # Upstream Reference
//!
//! `main.c:253-319` `become_copy_as_user()`; the privileged calls are at
//! `main.c:287-311`.

use std::io;

#[cfg(unix)]
use std::ffi::CStr;

/// A failed step of [`become_user`].
#[cfg(unix)]
#[derive(Debug)]
pub struct UserSwitchError {
    /// The call named in upstream's `"<call> failed"` message: `setgid`,
    /// `setgroups`, `initgroups` or `setuid` (which also covers `seteuid`).
    pub call: &'static str,
    /// The error the call returned.
    pub source: io::Error,
}

/// Permanently switches the process to `uid` and `gid`.
///
/// The supplementary groups become exactly `[gid]`; with `login` set,
/// `initgroups(login, gid)` then replaces them with that name's group set.
/// Every call runs while still privileged, so the order is fixed: `setgid`,
/// `setgroups`, `initgroups`, `setuid`, `seteuid`. glibc and musl apply each
/// call to every thread of the process, as a single-threaded upstream sees it.
///
/// upstream: main.c:287-311
///
/// # Errors
///
/// Returns the first failing call, typically with `EPERM` when the process is
/// not root and lacks `CAP_SETUID` / `CAP_SETGID`.
#[cfg(unix)]
pub fn become_user(uid: u32, gid: u32, login: Option<&CStr>) -> Result<(), UserSwitchError> {
    use nix::unistd::{Gid, Uid};

    let failed = |call| move |source: io::Error| UserSwitchError { call, source };
    let nix_gid = Gid::from_raw(gid);
    nix::unistd::setgid(nix_gid)
        .map_err(io::Error::from)
        .map_err(failed("setgid"))?;
    crate::privilege::set_supplementary_groups(&[gid]).map_err(failed("setgroups"))?;
    if let Some(name) = login {
        init_user_groups(name, nix_gid).map_err(failed("initgroups"))?;
    }
    let nix_uid = Uid::from_raw(uid);
    nix::unistd::setuid(nix_uid)
        .and_then(|()| nix::unistd::seteuid(nix_uid))
        .map_err(io::Error::from)
        .map_err(failed("setuid"))
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn init_user_groups(name: &CStr, gid: nix::unistd::Gid) -> io::Result<()> {
    nix::unistd::initgroups(name, gid).map_err(io::Error::from)
}

/// Apple targets: `nix` gates out `initgroups`, whose `basegid` is an `int`.
#[cfg(all(unix, target_vendor = "apple"))]
#[allow(unsafe_code)]
fn init_user_groups(name: &CStr, gid: nix::unistd::Gid) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and outlives the call, which only reads
    // it while installing the caller's group set.
    let rc = unsafe { libc::initgroups(name.as_ptr(), gid.as_raw() as libc::c_int) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Probes the calling process token for `SeImpersonatePrivilege`.
///
/// Returns `Ok(true)` when the privilege is present and enabled or
/// enabled-by-default, `Ok(false)` when absent, or an `io::Error`
/// wrapping the last OS error when the Win32 calls fail.
///
/// Each `unsafe` block here calls a well-documented Win32 API exactly
/// once with locally owned, correctly aligned out-pointers. The token
/// handle is closed via the `CloseHandleGuard` RAII helper so the
/// privilege probe is leak-free even on error paths.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn holds_impersonate_privilege() -> io::Result<bool> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, PRIVILEGE_SET, PrivilegeCheck,
        SE_IMPERSONATE_NAME, SE_PRIVILEGE_ENABLED, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::{BOOL, PCWSTR};

    // Win32 `PRIVILEGE_SET.Control` flag: require every listed privilege
    // to be held. The constant is not exported as a named symbol by the
    // `windows` crate (winnt.h `PRIVILEGE_SET_ALL_NECESSARY` == 1).
    const PRIVILEGE_SET_ALL_NECESSARY: u32 = 1;

    // RAII wrapper that closes the process token on drop, including
    // when an early `?` propagates an error.
    struct CloseHandleGuard(HANDLE);
    impl Drop for CloseHandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: the handle came from OpenProcessToken and is
                // still valid until this Drop runs.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that does not
    // require closing. OpenProcessToken writes the real token handle
    // into `token`, which we then own and close via the RAII guard.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token)
            .map_err(|err| io::Error::other(format!("OpenProcessToken failed: {err}")))?;
    }
    let _token_guard = CloseHandleGuard(token);

    // Resolve the SeImpersonatePrivilege LUID on the local system.
    let mut luid = LUID::default();
    // SAFETY: SE_IMPERSONATE_NAME is a static null-terminated wide
    // string from the `windows` crate; PCWSTR::null() requests the
    // local system; `luid` is a local out-parameter we own.
    unsafe {
        LookupPrivilegeValueW(PCWSTR::null(), SE_IMPERSONATE_NAME, &raw mut luid)
            .map_err(|err| io::Error::other(format!("LookupPrivilegeValueW failed: {err}")))?;
    }

    let mut privilege_set = PRIVILEGE_SET {
        PrivilegeCount: 1,
        Control: PRIVILEGE_SET_ALL_NECESSARY,
        Privilege: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    let mut result = BOOL(0);
    // SAFETY: `token` is a valid TOKEN_QUERY handle (kept alive by the
    // RAII guard); `privilege_set` is a properly initialised
    // single-entry structure we own; `result` is a local BOOL we own.
    unsafe {
        PrivilegeCheck(token, &raw mut privilege_set, &raw mut result)
            .map_err(|err| io::Error::other(format!("PrivilegeCheck failed: {err}")))?;
    }

    Ok(result.0 != 0)
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn impersonate_probe_completes() {
        super::holds_impersonate_privilege().expect("privilege probe should succeed");
    }
}
