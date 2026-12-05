//! Host user and group database lookups (Unix).
//!
//! Byte-faithful wrappers over the reentrant `getpwuid_r`, `getpwnam_r`,
//! `getgrgid_r` and `getgrnam_r` calls, plus `getgrouplist`. Names are raw
//! bytes, as upstream sends them on the wire; `nix::unistd::User` is not used
//! because it decodes names lossily and looks them up only by `&str`.
//!
//! # Upstream Reference
//!
//! - `uidlist.c:110-195` - `uid_to_user()`, `gid_to_group()`, `user_to_uid()`,
//!   `group_to_gid()` call `getpwuid`, `getgrgid`, `getpwnam`, `getgrnam`.
//! - `uidlist.c:578-622` - `getallgroups()`: `getpwuid()`, then
//!   `getgrouplist(pw->pw_name, pw->pw_gid, ...)`.

use std::ffi::{CStr, CString};
use std::io;
use std::mem::MaybeUninit;
use std::ptr;

/// Returns the user name for `uid`, or `None` when the database has no entry.
pub fn user_name(uid: u32) -> io::Result<Option<Vec<u8>>> {
    passwd_by_uid(uid, |pwd| entry_name(pwd.pw_name))
}

/// Returns the uid for the user `name`, or `None` when the database has no
/// entry. A name with an interior NUL byte cannot exist and yields `None`.
#[allow(unsafe_code)]
pub fn user_uid(name: &[u8]) -> io::Result<Option<u32>> {
    let Ok(name) = CString::new(name) else {
        return Ok(None);
    };
    lookup_entry(
        |pwd, buf, len, result| {
            // SAFETY: `name` is NUL-terminated; `pwd`, `buf` (`len` bytes) and
            // `result` point to storage owned by `lookup_entry` for this call.
            unsafe { libc::getpwnam_r(name.as_ptr(), pwd, buf, len, result) }
        },
        |pwd: &libc::passwd| pwd.pw_uid,
    )
}

/// Returns the group name for `gid`, or `None` when the database has no entry.
#[allow(unsafe_code)]
pub fn group_name(gid: u32) -> io::Result<Option<Vec<u8>>> {
    lookup_entry(
        |grp, buf, len, result| {
            // SAFETY: `grp`, `buf` (`len` bytes) and `result` point to storage
            // owned by `lookup_entry` for this call.
            unsafe { libc::getgrgid_r(gid as libc::gid_t, grp, buf, len, result) }
        },
        |grp: &libc::group| entry_name(grp.gr_name),
    )
}

/// Returns the gid for the group `name`, or `None` when the database has no
/// entry. A name with an interior NUL byte cannot exist and yields `None`.
#[allow(unsafe_code)]
pub fn group_gid(name: &[u8]) -> io::Result<Option<u32>> {
    let Ok(name) = CString::new(name) else {
        return Ok(None);
    };
    lookup_entry(
        |grp, buf, len, result| {
            // SAFETY: `name` is NUL-terminated; `grp`, `buf` (`len` bytes) and
            // `result` point to storage owned by `lookup_entry` for this call.
            unsafe { libc::getgrnam_r(name.as_ptr(), grp, buf, len, result) }
        },
        |grp: &libc::group| grp.gr_gid,
    )
}

/// A user's login name and primary gid from the passwd database.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PasswdEntry {
    /// Login name, as raw bytes.
    pub name: Vec<u8>,
    /// Primary (login) group id.
    pub gid: u32,
}

/// Returns the passwd entry for `uid`, or `None` when the database has none.
pub fn passwd_entry(uid: u32) -> io::Result<Option<PasswdEntry>> {
    passwd_by_uid(uid, |pwd| PasswdEntry {
        name: entry_name(pwd.pw_name),
        gid: pwd.pw_gid,
    })
}

/// Returns the calling process's supplementary group IDs.
///
/// Whether the effective gid is included is platform-defined, as for
/// `getgroups(2)`. upstream: uidlist.c:202-206 `is_in_group()`.
///
/// # Errors
///
/// Returns the `getgroups(2)` error, for example `EPERM` from a seccomp filter.
pub fn supplementary_groups() -> io::Result<Vec<u32>> {
    rustix::process::getgroups()
        .map(|groups| {
            groups
                .into_iter()
                .map(rustix::process::Gid::as_raw)
                .collect()
        })
        .map_err(io::Error::from)
}

/// Returns every gid the user `uid` belongs to, primary group first.
///
/// Fails with `NotFound` when `uid` has no passwd entry, as upstream's
/// `getallgroups()` returns "getpwuid failed".
pub fn user_groups(uid: u32) -> io::Result<Vec<u32>> {
    let entry = passwd_entry(uid)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no passwd entry for uid {uid}"),
        )
    })?;
    let name = CString::new(entry.name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "user name contains an interior NUL byte",
        )
    })?;
    group_list(&name, entry.gid)
}

#[allow(unsafe_code)]
fn passwd_by_uid<T>(uid: u32, read: impl FnOnce(&libc::passwd) -> T) -> io::Result<Option<T>> {
    lookup_entry(
        |pwd, buf, len, result| {
            // SAFETY: `pwd`, `buf` (`len` bytes) and `result` point to storage
            // owned by `lookup_entry` for this call.
            unsafe { libc::getpwuid_r(uid as libc::uid_t, pwd, buf, len, result) }
        },
        read,
    )
}

/// Runs one reentrant `get*_r` lookup, doubling the scratch buffer on
/// `ERANGE`, and maps the entry through `read` while the buffer is alive.
#[allow(unsafe_code)]
fn lookup_entry<E, T>(
    mut call: impl FnMut(*mut E, *mut libc::c_char, usize, *mut *mut E) -> libc::c_int,
    read: impl FnOnce(&E) -> T,
) -> io::Result<Option<T>> {
    let mut buffer = vec![0_u8; 1024];
    loop {
        let mut entry = MaybeUninit::<E>::zeroed();
        let mut result: *mut E = ptr::null_mut();
        let errno = call(
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &raw mut result,
        );
        match errno {
            0 if result.is_null() => return Ok(None),
            // SAFETY: a zero return with a non-null `result` means the call
            // filled `entry`; its string fields point into `buffer`, which
            // outlives `read`.
            0 => return Ok(Some(read(unsafe { entry.assume_init_ref() }))),
            libc::ERANGE => buffer.resize(buffer.len().saturating_mul(2), 0),
            errno => return Err(io::Error::from_raw_os_error(errno)),
        }
    }
}

/// Copies a database entry's name field, treating a null pointer as empty.
#[allow(unsafe_code)]
fn entry_name(name: *const libc::c_char) -> Vec<u8> {
    if name.is_null() {
        return Vec::new();
    }
    // SAFETY: a non-null name field of a filled passwd/group entry is a
    // NUL-terminated string inside the lookup's live scratch buffer.
    unsafe { CStr::from_ptr(name) }.to_bytes().to_vec()
}

#[cfg(not(target_vendor = "apple"))]
fn group_list(name: &CStr, primary: u32) -> io::Result<Vec<u32>> {
    let groups = nix::unistd::getgrouplist(name, nix::unistd::Gid::from_raw(primary))
        .map_err(|err| io::Error::from_raw_os_error(err as i32))?;
    Ok(groups.into_iter().map(nix::unistd::Gid::as_raw).collect())
}

/// Apple targets: `nix` gates out `getgrouplist`, and Apple's variant takes an
/// `int` array, returning -1 with the required count when it is too small.
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
fn group_list(name: &CStr, primary: u32) -> io::Result<Vec<u32>> {
    let mut ngroups: libc::c_int = 32;
    loop {
        let mut groups = vec![0 as libc::c_int; ngroups.max(1) as usize];
        // SAFETY: `name` is NUL-terminated; `groups` holds `ngroups` entries and
        // the call writes at most that many, updating `ngroups`.
        let rc = unsafe {
            libc::getgrouplist(
                name.as_ptr(),
                primary as libc::c_int,
                groups.as_mut_ptr(),
                &raw mut ngroups,
            )
        };
        if rc >= 0 {
            groups.truncate(ngroups.max(0) as usize);
            return Ok(groups.into_iter().map(|gid| gid as u32).collect());
        }
        if ngroups <= groups.len() as libc::c_int {
            return Err(io::Error::other("getgrouplist failed to size group list"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_round_trips_by_id_and_name() {
        let name = user_name(0).unwrap().expect("uid 0 has a passwd entry");
        assert_eq!(user_uid(&name).unwrap(), Some(0));
        let group = group_name(0).unwrap().expect("gid 0 has a group entry");
        assert_eq!(group_gid(&group).unwrap(), Some(0));
    }

    #[test]
    fn missing_entries_are_none_not_errors() {
        assert_eq!(user_uid(b"oc-rsync-no-such-user").unwrap(), None);
        assert_eq!(group_gid(b"oc-rsync-no-such-group").unwrap(), None);
        assert_eq!(user_uid(b"a\0b").unwrap(), None);
        assert_eq!(group_gid(b"a\0b").unwrap(), None);
    }

    #[test]
    fn passwd_entry_matches_the_name_lookup() {
        let entry = passwd_entry(0).unwrap().expect("uid 0 has a passwd entry");
        assert_eq!(Some(entry.name), user_name(0).unwrap());
        assert_eq!(entry.gid, 0);
    }

    #[test]
    fn user_groups_starts_with_the_primary_group() {
        let groups = user_groups(0).unwrap();
        assert_eq!(groups.first(), Some(&0));
    }

    /// The group gate must see the kernel's list: a short or garbled read
    /// would skip every supplementary-group chown. `id -G` prints the same
    /// list with the effective gid added.
    #[test]
    fn supplementary_groups_are_the_ones_id_reports() {
        let output = std::process::Command::new("id")
            .arg("-G")
            .output()
            .expect("run id -G");
        let reported: Vec<u32> = String::from_utf8(output.stdout)
            .expect("utf-8")
            .split_whitespace()
            .map(|gid| gid.parse().expect("numeric gid"))
            .collect();
        for gid in supplementary_groups().expect("getgroups") {
            assert!(reported.contains(&gid), "{gid} not in {reported:?}");
        }
    }
}
