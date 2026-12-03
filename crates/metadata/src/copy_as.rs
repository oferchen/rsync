//! Privilege switching for `--copy-as=USER[:GROUP]`.
//!
//! This module provides a permanent, irreversible privilege drop so that file
//! I/O on the receiver/generator side executes under the specified user (and
//! optionally group) identity, mirroring upstream rsync's
//! `become_copy_as_user()` (main.c). Unlike a reversible `seteuid` switch, the
//! drop sets the real, effective, AND saved-set uid and clears root's
//! supplementary groups, so the process can never regain root and never
//! retains privileged group memberships while writing files.
//!
//! # Platform Support
//!
//! - **Unix**: `setgid` -> `setgroups`/`initgroups` -> `setuid` -> `seteuid`
//!   through `platform::user_switch::become_user`. Requires the process to be running as root (euid 0) or to
//!   possess `CAP_SETUID` / `CAP_SETGID`.
//! - **Windows**: Returns a descriptive `Unsupported` error. The POSIX
//!   `--copy-as=USER` flow takes no password and assumes the process can
//!   change effective identity without one (root or a `CAP_SETUID`
//!   capability). The Win32 equivalent is `LogonUserW` +
//!   `ImpersonateLoggedOnUser`, which generally requires either a
//!   password (not exposed by `--copy-as`) or `SeTcbPrivilege` /
//!   `SeImpersonatePrivilege` plus an S4U logon. We surface a clear
//!   error rather than silently dropping the option; full token
//!   impersonation is tracked as a follow-up.
//! - **Other non-Unix**: Returns `Unsupported`.
//!
//! # Upstream Reference
//!
//! - `main.c:become_copy_as_user()` (rsync 3.2.0+) - the permanent
//!   `setgid`/`setgroups`/`setuid` drop this module mirrors
//! - `main.c` - `--copy-as` parsing and initial identity resolution

use std::ffi::OsStr;
use std::io;

/// Resolved numeric identifiers from a `--copy-as=USER[:GROUP]` specification.
///
/// After parsing the user and optional group strings into numeric IDs,
/// this struct holds the resolved values ready for `seteuid` / `setegid`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CopyAsIds {
    /// Target effective user ID.
    pub uid: u32,
    /// Target effective group ID, if a group was specified.
    pub gid: Option<u32>,
}

/// Parses a `USER[:GROUP]` specification into resolved numeric identifiers.
///
/// Resolution order for each component:
/// 1. Try parsing as a numeric ID.
/// 2. Fall back to NSS lookup (`getpwnam` / `getgrnam`).
///
/// # Errors
///
/// Returns an error if the user or group cannot be resolved to a numeric ID.
pub fn parse_copy_as_spec(spec: &OsStr) -> io::Result<CopyAsIds> {
    let spec_str = spec.to_string_lossy();
    let (user_part, group_part) = match spec_str.find(':') {
        Some(pos) => {
            let (u, g) = spec_str.split_at(pos);
            (u, Some(&g[1..]))
        }
        None => (spec_str.as_ref(), None),
    };

    if user_part.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty user name in --copy-as specification",
        ));
    }

    let uid = resolve_user(user_part)?;
    let gid = match group_part {
        Some(g) if !g.is_empty() => Some(resolve_group(g)?),
        _ => None,
    };

    Ok(CopyAsIds { uid, gid })
}

/// Resolves a user string to a numeric UID.
///
/// Tries numeric parsing first, then falls back to NSS lookup.
fn resolve_user(user: &str) -> io::Result<u32> {
    if let Ok(uid) = user.parse::<u32>() {
        return Ok(uid);
    }

    resolve_user_by_name(user)
}

/// Resolves a group string to a numeric GID.
///
/// Tries numeric parsing first, then falls back to NSS lookup.
fn resolve_group(group: &str) -> io::Result<u32> {
    if let Ok(gid) = group.parse::<u32>() {
        return Ok(gid);
    }

    resolve_group_by_name(group)
}

#[cfg(unix)]
fn resolve_user_by_name(name: &str) -> io::Result<u32> {
    match crate::id_lookup::lookup_user_by_name(name.as_bytes())? {
        Some(uid) => Ok(uid),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("unknown user '{name}' in --copy-as"),
        )),
    }
}

#[cfg(unix)]
fn resolve_group_by_name(name: &str) -> io::Result<u32> {
    match crate::id_lookup::lookup_group_by_name(name.as_bytes())? {
        Some(gid) => Ok(gid),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("unknown group '{name}' in --copy-as"),
        )),
    }
}

/// Permanently drops the process to the `--copy-as` user (and group)
/// identity, mirroring upstream rsync's `become_copy_as_user()`.
///
/// The drop is COMPLETE and IRREVERSIBLE, in the canonical secure order
/// ("Setuid Demystified"): supplementary groups are cleared/replaced, the gid
/// is set, then the uid is set LAST via `setuid(2)`, which sets the real,
/// effective, AND saved-set uid. Consequences that match upstream and that the
/// prior reversible `seteuid`-only switch did NOT provide:
///
/// - the process cannot regain root (saved-set uid is no longer 0), so a
///   compromised transfer has no re-elevation path, and
/// - root's supplementary group memberships are dropped, so files are never
///   created with groups the target user does not hold.
///
/// # Errors
///
/// Returns an error if the target uid cannot be resolved to a passwd entry, or
/// if any of `setgid`/`setgroups`/`initgroups`/`setuid`/`seteuid` fails
/// (typically insufficient privilege: the process must be root or hold
/// `CAP_SETUID`/`CAP_SETGID`).
///
/// # Upstream Reference
///
/// - `main.c:become_copy_as_user()` (rsync 3.2.0+): `setgid` ->
///   `setgroups(1,&gid)`/`initgroups(user,gid)` -> `setuid` -> `seteuid`, then
///   re-cache `our_uid`/`our_gid`/`am_root`.
#[cfg(unix)]
pub fn become_copy_as_user(ids: &CopyAsIds) -> io::Result<()> {
    // Resolve the passwd entry once: its login gid (used when no explicit
    // group is given) and name (needed for initgroups).
    let entry = platform::user_db::passwd_entry(ids.uid)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("unknown uid {} for --copy-as", ids.uid),
        )
    })?;

    // upstream: main.c:283 - the user's login gid when no group is given, and
    // main.c:299 - initgroups only in that case.
    let (gid, login) = match ids.gid {
        Some(gid) => (gid, None),
        None => {
            let name = std::ffi::CString::new(entry.name)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
            (entry.gid, Some(name))
        }
    };
    platform::user_switch::become_user(ids.uid, gid, login.as_deref())?;

    // Re-cache the process identity so the metadata ownership gates observe the
    // new uid/gid (upstream re-runs `our_uid = MY_UID(); am_root = ...`).
    crate::identity::set_process_identity(ids.uid, gid);
    Ok(())
}

/// Attempts to drop to the `--copy-as` identity on Windows.
///
/// The POSIX `--copy-as` contract is "drop to USER[:GROUP] without a
/// password". On Windows this maps to `LogonUserW` +
/// `ImpersonateLoggedOnUser`, which either needs the target user's
/// password (not exposed by the CLI flag) or `SeTcbPrivilege` /
/// `SeImpersonatePrivilege` plus an S4U logon. Until the
/// `CopyAsIds`-driven impersonation flow is wired through to the
/// `platform::privilege::drop_privileges_windows` helper, this function
/// probes the calling process token for `SeImpersonatePrivilege` and
/// returns a descriptive error in both branches so users see a loud
/// failure instead of a silent no-op.
///
/// # Errors
///
/// - `ErrorKind::PermissionDenied` when the process token lacks
///   `SeImpersonatePrivilege`.
/// - `ErrorKind::Unsupported` when the privilege is present (token
///   impersonation flow is not yet wired to this entry point).
/// - Lower-level `io::Error::other` if the probe itself fails
///   (for example, `OpenProcessToken` returns an error).
///
/// # Upstream Reference
///
/// - `main.c:become_copy_as_user()` - the POSIX routine this mirrors; upstream
///   has no Windows counterpart.
#[cfg(windows)]
pub fn become_copy_as_user(_ids: &CopyAsIds) -> io::Result<()> {
    if platform::user_switch::holds_impersonate_privilege()? {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--copy-as on Windows requires LogonUserW + ImpersonateLoggedOnUser \
             token impersonation, which is not yet wired. The calling process \
             has SeImpersonatePrivilege; rerun the transfer on a Unix host or \
             track the follow-up for S4U logon support.",
        ))
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "--copy-as on Windows requires SeImpersonatePrivilege (or a \
             password-based LogonUserW flow, which --copy-as does not \
             accept). Grant the privilege via secpol.msc -> Local Policies \
             -> User Rights Assignment -> 'Impersonate a client after \
             authentication', or rerun the transfer on a Unix host.",
        ))
    }
}

/// Privilege switch for non-Unix, non-Windows targets.
///
/// Returns `Unsupported` so callers surface a loud error instead of
/// silently dropping `--copy-as`.
#[cfg(not(any(unix, windows)))]
pub fn become_copy_as_user(_ids: &CopyAsIds) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "--copy-as is not supported on this platform",
    ))
}

#[cfg(not(unix))]
fn resolve_user_by_name(name: &str) -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("user name resolution not supported on this platform: '{name}'"),
    ))
}

#[cfg(not(unix))]
fn resolve_group_by_name(name: &str) -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("group name resolution not supported on this platform: '{name}'"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn parse_user_only_numeric() {
        let spec = OsString::from("1000");
        let ids = parse_copy_as_spec(&spec).unwrap();
        assert_eq!(ids.uid, 1000);
        assert_eq!(ids.gid, None);
    }

    #[test]
    fn parse_user_and_group_numeric() {
        let spec = OsString::from("1000:1001");
        let ids = parse_copy_as_spec(&spec).unwrap();
        assert_eq!(ids.uid, 1000);
        assert_eq!(ids.gid, Some(1001));
    }

    #[test]
    fn parse_user_with_empty_group() {
        let spec = OsString::from("1000:");
        let ids = parse_copy_as_spec(&spec).unwrap();
        assert_eq!(ids.uid, 1000);
        assert_eq!(ids.gid, None);
    }

    #[test]
    fn parse_empty_user_fails() {
        let spec = OsString::from("");
        assert!(parse_copy_as_spec(&spec).is_err());
    }

    #[test]
    fn parse_colon_only_fails() {
        let spec = OsString::from(":1000");
        let err = parse_copy_as_spec(&spec).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn parse_root_user_by_name() {
        let spec = OsString::from("root");
        let ids = parse_copy_as_spec(&spec).unwrap();
        assert_eq!(ids.uid, 0);
        assert_eq!(ids.gid, None);
    }

    #[cfg(unix)]
    #[test]
    fn parse_nonexistent_user_fails() {
        let spec = OsString::from("nonexistent_user_xyz_99999");
        assert!(parse_copy_as_spec(&spec).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn parse_nonexistent_group_fails() {
        let spec = OsString::from("0:nonexistent_group_xyz_99999");
        assert!(parse_copy_as_spec(&spec).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn become_copy_as_user_unknown_uid_fails_before_dropping() {
        // `become_copy_as_user` performs a PERMANENT, irreversible privilege
        // drop, so it cannot be exercised for real inside the shared test
        // process without corrupting every later test. The one branch that is
        // safe to unit-test is the passwd lookup, which runs BEFORE any
        // privileged syscall: an unresolvable uid must fail with NotFound and
        // leave the process identity untouched. The real drop is validated by
        // an as-root integration run against upstream, not here.
        let euid_before = platform::privilege::effective_uid();
        let egid_before = platform::privilege::effective_gid();

        // No single uid constant is portably unallocated: macOS maps `nobody`
        // to `(uid_t)-2` == 0xFFFF_FFFE, Linux maps it to 65534. Scan down from
        // the top of the range until we find a uid with no passwd entry, so the
        // lookup inside become_copy_as_user misses BEFORE any privileged syscall.
        let uid = {
            let mut raw = 0xFFFF_FFFEu32;
            while platform::user_db::passwd_entry(raw)
                .ok()
                .flatten()
                .is_some()
            {
                raw -= 1;
            }
            raw
        };
        let ids = CopyAsIds { uid, gid: None };
        let err = become_copy_as_user(&ids).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        assert_eq!(platform::privilege::effective_uid(), euid_before);
        assert_eq!(platform::privilege::effective_gid(), egid_before);
    }

    #[test]
    fn copy_as_ids_clone() {
        let ids = CopyAsIds {
            uid: 1000,
            gid: Some(1001),
        };
        let cloned = ids;
        assert_eq!(ids, cloned);
    }

    #[test]
    fn copy_as_ids_debug() {
        let ids = CopyAsIds {
            uid: 1000,
            gid: Some(1001),
        };
        let debug = format!("{ids:?}");
        assert!(debug.contains("1000"));
        assert!(debug.contains("1001"));
    }

    #[test]
    fn resolve_user_numeric() {
        assert_eq!(resolve_user("0").unwrap(), 0);
        assert_eq!(resolve_user("65534").unwrap(), 65534);
    }

    #[test]
    fn resolve_group_numeric() {
        assert_eq!(resolve_group("0").unwrap(), 0);
        assert_eq!(resolve_group("65534").unwrap(), 65534);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_user_by_name_root() {
        assert_eq!(resolve_user("root").unwrap(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn windows_switch_returns_descriptive_error() {
        // The probe inspects the calling process token. CI runners
        // typically do not hold SeImpersonatePrivilege, so the error
        // should be PermissionDenied. Elevated runners may instead
        // hit the Unsupported branch. Accept either outcome and
        // assert the error message names the missing capability.
        let ids = CopyAsIds {
            uid: 1000,
            gid: Some(1000),
        };
        let err = become_copy_as_user(&ids).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
            ),
            "unexpected error kind {:?}: {err}",
            err.kind()
        );
        let msg = err.to_string();
        assert!(
            msg.contains("--copy-as"),
            "error message should mention --copy-as: {msg}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_switch_without_group_returns_error() {
        let ids = CopyAsIds { uid: 0, gid: None };
        let err = become_copy_as_user(&ids).unwrap_err();
        assert!(matches!(
            err.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
        ));
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_resolve_user_by_name_returns_unsupported() {
        let err = resolve_user_by_name("root").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_resolve_group_by_name_returns_unsupported() {
        let err = resolve_group_by_name("wheel").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_parse_named_user_fails() {
        let spec = OsString::from("root");
        let err = parse_copy_as_spec(&spec).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_parse_named_group_fails() {
        let spec = OsString::from("0:wheel");
        let err = parse_copy_as_spec(&spec).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
