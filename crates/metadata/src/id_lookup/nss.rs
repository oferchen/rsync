//! POSIX NSS lookup functions for UID/GID name resolution.
//!
//! The reentrant `getpw*_r` / `getgr*_r` calls live in `platform::user_db`.
//! A thread-local name converter, when installed, *replaces* the database call
//! rather than being tried ahead of it - see
//! [`with_name_converter`](super::converter::with_name_converter).
//!
//! upstream: uidlist.c - getpwuid / getpwnam / getgrgid / getgrnam usage

use super::converter::with_name_converter;
use super::error::{LookupError, LookupResult, UserGroupsError};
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
/// The groups are those of the account called `username`, never those of
/// another account with the same uid. A gid without a name entry is skipped,
/// just as upstream drops a NULL `gid_to_group()` result. A user with no passwd
/// entry has no groups.
///
/// Used by the rsync daemon to authorize an `auth users = @group` token: the
/// token (minus the `@`) is `wildmatch`ed against each returned group name.
///
/// # Errors
///
/// [`UserGroupsError::NameDiffers`] when the database spells the account
/// differently, and [`UserGroupsError::Lookup`] when the groups cannot be read.
/// The caller must refuse the login in both cases: treating them as "no groups"
/// would skip an `@group:deny` rule.
///
/// upstream: rsync 3.5.3 authenticate.c:458-479 `auth_server()` - `getpwnam()`,
/// the name comparison, `getallgroups_for_user()`, then `gid_to_group()`.
pub fn groups_for_user(username: &str) -> Result<Vec<String>, UserGroupsError> {
    match user_db::passwd_entry_by_name(username.as_bytes()).map_err(UserGroupsError::Lookup)? {
        Some(account) => groups_of_account(username, &account),
        None => Ok(Vec::new()),
    }
}

fn groups_of_account(
    username: &str,
    account: &user_db::PasswdEntry,
) -> Result<Vec<String>, UserGroupsError> {
    if account.name != username.as_bytes() {
        return Err(UserGroupsError::NameDiffers);
    }
    let gids = user_db::account_groups(account).map_err(UserGroupsError::Lookup)?;
    // upstream: rsync 3.5.3 uidlist.c `getallgroups_for_user()` - an account has
    // at least its primary group, so an empty list is a failed lookup.
    if gids.is_empty() {
        return Err(UserGroupsError::Lookup(io::Error::other(
            "the group list is empty",
        )));
    }
    let mut names = Vec::with_capacity(gids.len());
    for gid in gids {
        let name = lookup_group_name(gid).map_err(|err| UserGroupsError::Lookup(err.into()))?;
        if let Some(name) = name.and_then(|name| String::from_utf8(name).ok()) {
            names.push(name);
        }
    }
    Ok(names)
}

#[cfg(test)]
mod user_groups_tests {
    use super::*;

    /// A directory service that ignores case answers `ROOT` with the entry for
    /// `root`. Accepting that spelling would let a user step around a rule that
    /// names the account.
    #[test]
    fn a_differently_spelled_account_name_is_refused() {
        let root = user_db::passwd_entry(0).unwrap().unwrap();
        assert!(matches!(
            groups_of_account("ROOT", &root),
            Err(UserGroupsError::NameDiffers)
        ));
        assert!(groups_of_account("root", &root).is_ok());
    }

    #[test]
    fn an_unknown_user_has_no_groups() {
        assert_eq!(
            groups_for_user("no-such-account-zz").unwrap(),
            Vec::<String>::new()
        );
    }
}
