//! Privilege switching for `--copy-as=USER[:GROUP]`.
//!
//! [`become_copy_as_user`] is upstream's `become_copy_as_user()` (main.c:253-318):
//! the spec is resolved the way `user_to_uid()` / `group_to_gid()` resolve
//! it, then the process drops permanently to that identity. The drop sets the
//! real, effective and saved uid and replaces root's supplementary groups, so
//! the process can never regain root while writing files.
//!
//! The caller switches before it opens or creates anything at the
//! destination, as upstream's `client_run()` and `do_server_recv()` do. File
//! descriptors opened earlier keep the access they were opened with; io_uring
//! requests take the submitting task's credentials, so rings submit as the new
//! identity once the switch is done; a Landlock domain is not tied to the uid
//! and stays in force.
//!
//! # Platform Support
//!
//! - **Unix**: `setgid` -> `setgroups` -> `initgroups` -> `setuid` ->
//!   `seteuid` through `platform::user_switch::become_user`. Requires root or
//!   `CAP_SETUID` / `CAP_SETGID`.
//! - **Windows**: refused with a descriptive error. The Win32 equivalent is
//!   `LogonUserW` + `ImpersonateLoggedOnUser`, which needs a password (not
//!   exposed by `--copy-as`) or an S4U logon with `SeTcbPrivilege`.
//! - **Other non-Unix**: refused.

use std::ffi::OsStr;
use std::io;

/// Why [`become_copy_as_user`] stopped.
///
/// [`Display`](std::fmt::Display) renders the line upstream prints, without
/// the program name an rsyserr line starts with; [`Self::is_rsyserr`] tells
/// the reporter whether to prefix it.
#[derive(Debug)]
pub enum CopyAsError {
    /// The user part names no user: `Invalid copy-as user: %s` (main.c:269).
    InvalidUser(String),
    /// The group part names no group: `Invalid copy-as group: %s` (main.c:275).
    InvalidGroup(String),
    /// An all-digit id that overflows: `Invalid ID number: %s` (uidlist.c:84).
    InvalidIdNumber(String),
    /// A failed call, reported with rsyserr as `[who] <call> failed`
    /// (main.c:281, :288, :293, :299, :309).
    Syscall {
        /// Upstream's `who_am_i()` for the side that failed.
        who: &'static str,
        /// The name upstream's message gives the call.
        call: &'static str,
        /// The errno the call left.
        errno: i32,
    },
    /// The platform has no password-less identity switch.
    Unsupported(io::Error),
}

impl CopyAsError {
    /// Whether upstream reports this through rsyserr, whose line starts with
    /// the program name.
    #[must_use]
    pub const fn is_rsyserr(&self) -> bool {
        matches!(self, Self::Syscall { .. })
    }
}

impl std::fmt::Display for CopyAsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUser(name) => write!(f, "Invalid copy-as user: {name}"),
            Self::InvalidGroup(name) => write!(f, "Invalid copy-as group: {name}"),
            Self::InvalidIdNumber(num) => write!(f, "Invalid ID number: {num}"),
            Self::Syscall { who, call, errno } => write!(
                f,
                "[{who}] {call} failed: {} ({errno})",
                logging::strerror(*errno)
            ),
            Self::Unsupported(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for CopyAsError {}

/// Permanently drops the process to the `--copy-as` identity.
///
/// `spec` is `USER[:GROUP]`; `who` is upstream's `who_am_i()` for this side,
/// used by the `--debug=cmd2` trace line.
///
/// # Errors
///
/// See [`CopyAsError`]. Nothing is changed when the spec does not resolve.
///
/// # Upstream Reference
///
/// `main.c:253-318` `become_copy_as_user()`.
#[cfg(unix)]
pub fn become_copy_as_user(spec: &OsStr, who: &'static str) -> Result<(), CopyAsError> {
    use std::os::unix::ffi::OsStrExt;

    logging::debug_log!(Cmd, 2, "[{}] copy_as={}", who, spec.to_string_lossy());

    // upstream: main.c:265-266 - the group follows the first ':'.
    let bytes = spec.as_bytes();
    let (user, group) = match bytes.iter().position(|&b| b == b':') {
        Some(colon) => (&bytes[..colon], Some(&bytes[colon + 1..])),
        None => (bytes, None),
    };

    let uid = user_to_uid(user)?.ok_or_else(|| CopyAsError::InvalidUser(lossy(user)))?;
    let (gid, login) = match group {
        Some(group) => {
            let gid =
                group_to_gid(group)?.ok_or_else(|| CopyAsError::InvalidGroup(lossy(group)))?;
            (gid, None)
        }
        None => {
            // upstream: main.c:279-284 - the user's login gid; errno is whatever
            // getpwuid() left, 0 for a uid with no entry.
            let entry = platform::user_db::passwd_entry(uid)
                .map_err(|err| syscall(who, "getpwuid", &err))?
                .ok_or(CopyAsError::Syscall {
                    who,
                    call: "getpwuid",
                    errno: 0,
                })?;
            // upstream: main.c:298 - initgroups() is given the spec's user
            // text, not the passwd name, so a numeric spec matches no group
            // member list and keeps only the login gid.
            let login =
                std::ffi::CString::new(user).map_err(|_| CopyAsError::InvalidUser(lossy(user)))?;
            (entry.gid, Some(login))
        }
    };

    platform::user_switch::become_user(uid, gid, login.as_deref())
        .map_err(|err| syscall(who, err.call, &err.source))?;

    // upstream: main.c:313-315 - our_uid, our_gid and am_root follow the new
    // identity.
    crate::identity::set_process_identity(uid, gid);
    Ok(())
}

/// Refuses `--copy-as` on Windows; see the module docs.
#[cfg(windows)]
pub fn become_copy_as_user(_spec: &OsStr, _who: &'static str) -> Result<(), CopyAsError> {
    let err = if platform::user_switch::holds_impersonate_privilege()
        .map_err(CopyAsError::Unsupported)?
    {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "--copy-as on Windows requires LogonUserW + ImpersonateLoggedOnUser \
             token impersonation, which is not yet wired. The calling process \
             has SeImpersonatePrivilege; rerun the transfer on a Unix host or \
             track the follow-up for S4U logon support.",
        )
    } else {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "--copy-as on Windows requires SeImpersonatePrivilege (or a \
             password-based LogonUserW flow, which --copy-as does not \
             accept). Grant the privilege via secpol.msc -> Local Policies \
             -> User Rights Assignment -> 'Impersonate a client after \
             authentication', or rerun the transfer on a Unix host.",
        )
    };
    Err(CopyAsError::Unsupported(err))
}

/// Refuses `--copy-as` on targets without a Unix identity switch.
#[cfg(not(any(unix, windows)))]
pub fn become_copy_as_user(_spec: &OsStr, _who: &'static str) -> Result<(), CopyAsError> {
    Err(CopyAsError::Unsupported(io::Error::new(
        io::ErrorKind::Unsupported,
        "--copy-as is not supported on this platform",
    )))
}

/// upstream: uidlist.c:144-166 `user_to_uid(name, &uid, True)`.
#[cfg(unix)]
fn user_to_uid(name: &[u8]) -> Result<Option<u32>, CopyAsError> {
    name_or_number(name, crate::id_lookup::lookup_user_by_name)
}

/// upstream: uidlist.c:170-192 `group_to_gid(name, &gid, True)`.
#[cfg(unix)]
fn group_to_gid(name: &[u8]) -> Result<Option<u32>, CopyAsError> {
    name_or_number(name, crate::id_lookup::lookup_group_by_name)
}

/// An empty name resolves to nothing, an all-digit name is parsed as an id,
/// anything else goes to the name database; a lookup error counts as no
/// entry, as upstream's NULL `getpwnam()` / `getgrnam()` does.
#[cfg(unix)]
fn name_or_number(
    name: &[u8],
    lookup: fn(&[u8]) -> crate::id_lookup::LookupResult<u32>,
) -> Result<Option<u32>, CopyAsError> {
    if name.is_empty() {
        return Ok(None);
    }
    if name.iter().all(u8::is_ascii_digit) {
        return id_parse(name).map(Some);
    }
    Ok(lookup(name).ok().flatten())
}

#[cfg(unix)]
/// upstream: uidlist.c:76-94 `id_parse()` - decimal digits accumulated in
/// `id_t`, refusing a step whose wrapped result falls below the running value.
fn id_parse(digits: &[u8]) -> Result<u32, CopyAsError> {
    digits.iter().try_fold(0u32, |num, &digit| {
        let next = num.wrapping_mul(10).wrapping_add(u32::from(digit - b'0'));
        if next < num {
            Err(CopyAsError::InvalidIdNumber(lossy(digits)))
        } else {
            Ok(next)
        }
    })
}

#[cfg(unix)]
fn syscall(who: &'static str, call: &'static str, err: &io::Error) -> CopyAsError {
    CopyAsError::Syscall {
        who,
        call,
        errno: err.raw_os_error().unwrap_or(0),
    }
}

#[cfg(unix)]
fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    /// Upstream checks overflow with `tmp < num` on wrapped `id_t`
    /// arithmetic; the largest id parses and the next value is refused.
    #[test]
    fn id_parse_mirrors_upstream_overflow_check() {
        assert_eq!(id_parse(b"0").unwrap(), 0);
        assert_eq!(id_parse(b"0065534").unwrap(), 65534);
        assert_eq!(id_parse(b"4294967295").unwrap(), u32::MAX);
        for text in ["4294967296", "99999999999"] {
            match id_parse(text.as_bytes()) {
                Err(CopyAsError::InvalidIdNumber(shown)) => assert_eq!(shown, text),
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    /// The lines are upstream's verbatim; only the rsyserr line needs the
    /// program name in front.
    #[test]
    fn lines_match_upstream_text() {
        // rsyserr() prints the platform strerror(0): glibc "Success",
        // macOS "Undefined error: 0".
        let getpwuid_line = format!("[Receiver] getpwuid failed: {} (0)", logging::strerror(0));
        let cases = [
            (
                CopyAsError::InvalidUser("nosuchuser".into()),
                "Invalid copy-as user: nosuchuser",
                false,
            ),
            (
                CopyAsError::InvalidGroup(String::new()),
                "Invalid copy-as group: ",
                false,
            ),
            (
                CopyAsError::InvalidIdNumber("99999999999".into()),
                "Invalid ID number: 99999999999",
                false,
            ),
            (
                CopyAsError::Syscall {
                    who: "Receiver",
                    call: "getpwuid",
                    errno: 0,
                },
                getpwuid_line.as_str(),
                true,
            ),
        ];
        for (err, line, rsyserr) in cases {
            assert_eq!(err.to_string(), line);
            assert_eq!(err.is_rsyserr(), rsyserr, "{line}");
        }
    }

    #[cfg(unix)]
    fn refusal(spec: &str) -> CopyAsError {
        let euid = platform::privilege::effective_uid();
        let err = become_copy_as_user(OsStr::new(spec), "sender").unwrap_err();
        assert_eq!(
            platform::privilege::effective_uid(),
            euid,
            "{spec}: a refused spec must leave the identity alone"
        );
        err
    }

    /// Every spec upstream refuses before its first privileged call is
    /// refused here too, with the same class, and the identity is untouched.
    #[cfg(unix)]
    #[test]
    fn unresolvable_specs_are_refused_before_any_switch() {
        assert!(matches!(refusal(""), CopyAsError::InvalidUser(n) if n.is_empty()));
        assert!(matches!(refusal(":0"), CopyAsError::InvalidUser(n) if n.is_empty()));
        assert!(matches!(
            refusal("no_such_user_xyz_99999"),
            CopyAsError::InvalidUser(n) if n == "no_such_user_xyz_99999"
        ));
        // `+5` is not all digits, so it is a name lookup, not the id 5.
        assert!(matches!(refusal("+5"), CopyAsError::InvalidUser(n) if n == "+5"));
        assert!(matches!(
            refusal("99999999999"),
            CopyAsError::InvalidIdNumber(n) if n == "99999999999"
        ));
        assert!(matches!(refusal("0:"), CopyAsError::InvalidGroup(n) if n.is_empty()));
        assert!(matches!(
            refusal("0:no_such_group_xyz_99999"),
            CopyAsError::InvalidGroup(n) if n == "no_such_group_xyz_99999"
        ));
    }

    /// A numeric uid with no passwd entry and no group fails getpwuid with
    /// errno 0, as upstream reports `getpwuid failed: <strerror(0)> (0)`.
    #[cfg(unix)]
    #[test]
    fn uid_without_passwd_entry_fails_getpwuid() {
        // No uid is portably unallocated (macOS nobody is 0xFFFF_FFFE).
        let mut uid = 0xFFFF_FFFEu32;
        while platform::user_db::passwd_entry(uid)
            .ok()
            .flatten()
            .is_some()
        {
            uid -= 1;
        }
        match refusal(&uid.to_string()) {
            CopyAsError::Syscall { who, call, errno } => {
                assert_eq!((who, call, errno), ("sender", "getpwuid", 0));
            }
            other => panic!("{other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_with_a_message_naming_the_option() {
        match become_copy_as_user(OsStr::new("1000"), "sender") {
            Err(CopyAsError::Unsupported(err)) => {
                assert!(err.to_string().contains("--copy-as"), "{err}");
            }
            other => panic!("{other:?}"),
        }
    }
}
