//! POSIX NSS lookup functions for UID/GID name resolution.
//!
//! The reentrant `getpw*_r` / `getgr*_r` calls live in `platform::user_db`.
//! A thread-local name converter, when installed, *replaces* the database call
//! rather than being tried ahead of it - see
//! [`with_name_converter`](super::converter::with_name_converter).
//!
//! upstream: uidlist.c - getpwuid / getpwnam / getgrgid / getgrnam usage

use super::converter::with_name_converter;
use super::error::{LookupError, LookupResult};
use platform::user_db;
use std::io;

/// Looks up the username for a given UID.
///
/// Returns `Ok(Some(name))` if the user exists, `Ok(None)` if not found.
/// Uses `getpwuid_r` for thread-safe lookup. When a name converter is
/// installed via [`super::set_name_converter`], delegates to it instead.
pub fn lookup_user_name(uid: u32) -> LookupResult<Vec<u8>> {
    // upstream: uidlist.c:114-121 - the converter replaces getpwuid outright.
    if let Some(outcome) = with_name_converter(|nc| nc.uid_to_name(uid)) {
        return outcome
            .into_lookup()
            .map(|name| name.map(String::into_bytes));
    }

    user_db::user_name(uid).map_err(LookupError::Database)
}

/// Looks up the UID for a given username.
///
/// Returns `Ok(Some(uid))` if the user exists, `Ok(None)` if not found.
/// Uses `getpwnam_r` for thread-safe lookup. When a name converter is
/// installed via [`super::set_name_converter`], delegates to it instead.
pub fn lookup_user_by_name(name: &[u8]) -> LookupResult<u32> {
    // upstream: uidlist.c:146 `user_to_uid()` - an empty name is "no id",
    // decided before the converter or the host database is consulted.
    if name.is_empty() {
        return Ok(None);
    }

    // upstream: uidlist.c:154-158 - the converter replaces getpwnam outright.
    if let Ok(name_str) = std::str::from_utf8(name)
        && let Some(outcome) = with_name_converter(|nc| nc.name_to_uid(name_str))
    {
        return outcome.into_lookup();
    }

    user_db::user_uid(name).map_err(LookupError::Database)
}

/// Looks up the group name for a given GID.
///
/// Returns `Ok(Some(name))` if the group exists, `Ok(None)` if not found.
/// Uses `getgrgid_r` for thread-safe lookup. When a name converter is
/// installed via [`super::set_name_converter`], delegates to it instead.
pub fn lookup_group_name(gid: u32) -> LookupResult<Vec<u8>> {
    // upstream: uidlist.c:131-134 - the converter replaces getgrgid outright.
    if let Some(outcome) = with_name_converter(|nc| nc.gid_to_name(gid)) {
        return outcome
            .into_lookup()
            .map(|name| name.map(String::into_bytes));
    }

    user_db::group_name(gid).map_err(LookupError::Database)
}

/// Looks up the GID for a given group name.
///
/// Returns `Ok(Some(gid))` if the group exists, `Ok(None)` if not found.
/// Uses `getgrnam_r` for thread-safe lookup. When a name converter is
/// installed via [`super::set_name_converter`], delegates to it instead.
pub fn lookup_group_by_name(name: &[u8]) -> LookupResult<u32> {
    // upstream: uidlist.c:172 `group_to_gid()` - an empty name is "no id",
    // decided before the converter or the host database is consulted.
    if name.is_empty() {
        return Ok(None);
    }

    // upstream: uidlist.c:180-189 - the converter replaces getgrnam outright.
    if let Ok(name_str) = std::str::from_utf8(name)
        && let Some(outcome) = with_name_converter(|nc| nc.name_to_gid(name_str))
    {
        return outcome.into_lookup();
    }

    user_db::group_gid(name).map_err(LookupError::Database)
}

/// Returns every group the given uid belongs to, with the user's primary
/// group first.
///
/// Resolves the passwd entry for `uid` and calls `getgrouplist(pw_name,
/// pw_gid)` through `platform::user_db`. Used by the daemon to implement a
/// module `gid = *` directive, which installs the full group set with
/// `setgroups`.
///
/// upstream: uidlist.c:578 `getallgroups()` - `getpwuid()` then
/// `getgrouplist(pw->pw_name, pw->pw_gid, ...)`; consumed by
/// clientserver.c:712 `want_all_groups()` (called at clientserver.c:849) for `gid = *`.
pub fn supplementary_gids_for_uid(uid: u32) -> Result<Vec<u32>, io::Error> {
    user_db::user_groups(uid)
}

/// Returns the names of every group the named user belongs to, primary group
/// first, then supplementary groups.
///
/// Resolves the user's uid with `getpwnam`, enumerates the full group set with
/// `getgrouplist` (via [`supplementary_gids_for_uid`]), then maps each gid to
/// its group name with `getgrgid`. A gid without a name entry is skipped, just
/// as upstream drops a NULL `gid_to_group()` result. A user with no passwd
/// entry yields an empty list rather than an error, mirroring upstream's
/// `user_to_uid()` failure path (which treats the user as having no groups).
///
/// Used by the rsync daemon to authorize an `auth users = @group` token: the
/// token (minus the `@`) is `wildmatch`ed against each returned group name.
///
/// upstream: authenticate.c:379-387 `auth_server()` - `user_to_uid()` then
/// `getallgroups()` then `gid_to_group()` for each gid.
pub fn groups_for_user(username: &str) -> Result<Vec<String>, io::Error> {
    let Some(uid) = lookup_user_by_name(username.as_bytes())? else {
        return Ok(Vec::new());
    };
    let gids = supplementary_gids_for_uid(uid)?;
    let mut names = Vec::with_capacity(gids.len());
    for gid in gids {
        if let Some(name) = lookup_group_name(gid)?
            && let Ok(name) = String::from_utf8(name)
        {
            names.push(name);
        }
    }
    Ok(names)
}
