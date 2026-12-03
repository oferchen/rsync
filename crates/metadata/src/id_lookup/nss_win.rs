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

use std::io;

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
/// upstream: authenticate.c:379-391 `auth_server()` resolves the user's groups
/// and `wildmatch`es each against the `@group` token.
pub fn groups_for_user(username: &str) -> Result<Vec<String>, io::Error> {
    platform::group::local_groups_of_user(username)
}
