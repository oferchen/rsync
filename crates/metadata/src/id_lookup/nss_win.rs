//! Windows local-group membership for `auth users = @group`.
//!
//! POSIX resolves the authenticating user's group set with `getgrouplist`
//! (see `nss.rs`). Windows has no POSIX group database, so this module
//! enumerates the local groups an account belongs to via
//! `NetUserGetLocalGroups`. The direction matches the Unix path - the *user's*
//! groups, not the members of one named group - so a wildcard token like
//! `@admin*` can be matched against every group the user is in, mirroring
//! upstream `authenticate.c auth_server()`, which admits a client that is a
//! member of the named group.

use super::error::UserGroupsError;
use platform::{group, name_resolution};

/// Returns the names of every local group the named user belongs to, including
/// membership inherited through global groups.
///
/// Delegates to `platform::group::local_groups_of_user`, which calls
/// `NetUserGetLocalGroups` with `LG_INCLUDE_INDIRECT`, so a user who
/// belongs to a global group that is itself a member of a local group is still
/// reported. An account name that does not resolve yields an empty list rather
/// than an error, matching the Unix path (a missing passwd entry is treated as
/// "no groups") and upstream's `user_to_uid()` failure handling.
///
/// The username is passed to the API verbatim; both a bare `user` and a
/// qualified `DOMAIN\user` form are accepted by the local lookup.
///
/// # Errors
///
/// Windows matches account names without regard to case, so a login name that
/// is not spelled like the account gives [`UserGroupsError::NameDiffers`].
/// [`UserGroupsError::Lookup`] reports a failed group query.
///
/// upstream: rsync 3.5.3 authenticate.c `auth_server()` compares the
/// names, resolves the user's groups and `wildmatch`es each against the
/// `@group` token.
pub fn groups_for_user(username: &str) -> Result<Vec<String>, UserGroupsError> {
    let account = name_resolution::account_sid(username)
        .and_then(|sid| name_resolution::sid_account(&sid))
        .map(|(_, _, name)| name);
    let login = username.rsplit('\\').next().unwrap_or(username);
    if account.is_some_and(|name| name != login) {
        return Err(UserGroupsError::NameDiffers);
    }
    group::local_groups_of_user(username).map_err(UserGroupsError::Lookup)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The built-in account has the fixed id 500 but any name, as on CI where
    /// it is not called Administrator. Windows also resolves the name in upper
    /// case, which must not count as the same login name.
    #[test]
    fn a_differently_spelled_account_name_is_refused() {
        let name = name_resolution::rid_to_account_name(500).expect("built-in account");
        let upper = name.to_uppercase();
        assert_ne!(name, upper);
        assert!(groups_for_user(&name).is_ok());
        assert!(matches!(
            groups_for_user(&upper),
            Err(UserGroupsError::NameDiffers)
        ));
    }

    #[test]
    fn an_unknown_user_has_no_groups() {
        assert!(groups_for_user("no-such-account-zz").unwrap().is_empty());
    }
}
