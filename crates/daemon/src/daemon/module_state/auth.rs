use metadata::id_lookup::UserGroupsError;

/// Per-user access level override for rsync daemon authentication.
///
/// When a username in `auth users` includes a suffix (`:ro`, `:rw`, or `:deny`),
/// the access level overrides the module's default read_only/write_only settings.
///
/// upstream: authenticate.c:353-366 `auth_server()` - an `auth users` token
/// may carry a `:ro`, `:rw` or `:deny` suffix that controls per-user access
/// independently of the module's `read only` and `write only` settings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum UserAccessLevel {
    /// Use module's default access (read_only/write_only settings).
    #[default]
    Default,
    /// Read-only access regardless of module settings.
    ReadOnly,
    /// Read-write access regardless of module settings.
    ReadWrite,
    /// Deny access; upstream refuses with "denied by rule" (authenticate.c:408-409).
    Deny,
}

/// An authorized user with optional access level override.
///
/// Represents a user entry from the `auth users` directive in rsyncd.conf.
/// The access level defaults to `Default` (use module settings) unless
/// explicitly specified with a suffix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AuthUser {
    /// The username for authentication.
    pub(crate) username: String,
    /// Access level override for this user.
    pub(crate) access_level: UserAccessLevel,
}

impl AuthUser {
    /// Creates a new `AuthUser` with default access level.
    #[allow(dead_code)] // Used in tests and for future use
    pub(crate) fn new(username: String) -> Self {
        Self {
            username,
            access_level: UserAccessLevel::Default,
        }
    }

    /// A rule that matches no user, for an `auth users` value that names no one.
    ///
    /// It is the bare `@` token: a group rule with an empty pattern, which
    /// upstream tries against the user's group names and never matches
    /// (authenticate.c:391). A plain empty name would match an empty username.
    pub(crate) fn nobody() -> Self {
        Self::with_access("@".to_owned(), UserAccessLevel::Default)
    }

    /// Creates a new `AuthUser` with a specific access level.
    pub(crate) fn with_access(username: String, access_level: UserAccessLevel) -> Self {
        Self {
            username,
            access_level,
        }
    }
}

/// Enumerates every system group an authenticating user belongs to.
///
/// This is a seam over the system group database so that `auth users = @group`
/// matching can be exercised hermetically in tests. Production authentication
/// uses [`SystemGroupMembership`]; tests inject a deterministic resolver.
///
/// The direction mirrors upstream: it enumerates the *user's* groups (primary +
/// supplementary) rather than looking up the members of a single named group,
/// because an `@group` token may be a wildcard (`@admin*`) that has to be
/// matched against every group the user is in.
pub(crate) trait GroupMembership {
    /// Returns the names of all groups `user` belongs to, primary group first.
    ///
    /// # Errors
    ///
    /// An error is not "no groups": the login must be refused.
    fn groups_of(&self, user: &str) -> Result<Vec<String>, UserGroupsError>;
}

/// Production [`GroupMembership`] backed by the host group database.
///
/// Enumerates the named account's full group set via
/// `metadata::id_lookup::groups_for_user`. On Unix this is `getpwnam` +
/// `getgrouplist` + `getgrgid`; on Windows it is `NetUserGetLocalGroups`
/// (local groups the account belongs to, including indirect membership). On a
/// platform with neither database the set is empty, so no `@group` token can
/// match - matching upstream, which compiles the `@group` branch only when
/// `HAVE_GETGROUPLIST` is defined.
///
/// upstream: rsync 3.5.3 authenticate.c:458-485 `auth_server()` resolves the
/// authenticating user's groups with `getallgroups_for_user()` and
/// `wildmatch`es each against `tok+1`.
pub(crate) struct SystemGroupMembership;

impl GroupMembership for SystemGroupMembership {
    fn groups_of(&self, user: &str) -> Result<Vec<String>, UserGroupsError> {
        #[cfg(any(unix, windows))]
        {
            metadata::id_lookup::groups_for_user(user)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = user;
            Ok(Vec::new())
        }
    }
}

/// The `auth users` entry that authorized a client, plus the concrete system
/// group name that satisfied an `@group` token.
///
/// `group` carries the actual matched group name (e.g. `administrators` for a
/// `@admin*` token), not the token, because upstream hands that resolved name -
/// not the pattern - to `check_secret()` when looking up an `@group:` secret
/// line. It is `None` for a plain-username match.
///
/// upstream: authenticate.c:411 `auth_server()` -
/// `group_match >= 0 ? auth_uid_groups[group_match] : NULL`.
pub(crate) struct AuthMatch<'a> {
    /// The matched `auth users` entry, carrying its `:ro`/`:rw`/`:deny` suffix.
    pub(crate) user: &'a AuthUser,
    /// The resolved system group name for an `@group` match, else `None`.
    pub(crate) group: Option<String>,
}

/// Returns the first `auth users` entry that authorizes `username`, or
/// `Ok(None)` when no entry matches.
///
/// Mirrors the token loop in upstream `auth_server`: entries are evaluated in
/// configuration order and the first match wins. A plain token matches the
/// username via shell-wildcard `wildmatch` (which subsumes an exact literal
/// match); a token starting with `@` authorizes the user when any group they
/// belong to `wildmatch`es the token (minus the `@`) - so `@admin*` matches a
/// member of `administrators`. The matched entry's access suffix
/// (`:ro`/`:rw`/`:deny`) governs access downstream, so a matching `:deny` entry
/// still denies.
///
/// The user's group set is resolved lazily and at most once, only when an
/// `@group` token is reached, mirroring upstream's cached `auth_uid_groups`.
///
/// # Errors
///
/// The scan ends at the first `@group` token when the user's groups cannot be
/// used. Trying the later entries would step over that token, which may be a
/// `:deny` or `:ro` rule.
///
/// upstream: rsync 3.5.3 authenticate.c:433-492 `auth_server()` -
/// `wildmatch(tok, line)` for plain tokens; for `@group`,
/// `wildmatch(tok+1, auth_uid_groups[j])` over the authenticating user's own
/// groups, with a `break` on either lookup error.
pub(crate) fn authorize_auth_user<'a, G: GroupMembership>(
    entries: &'a [AuthUser],
    username: &str,
    groups: &G,
) -> Result<Option<AuthMatch<'a>>, UserGroupsError> {
    let mut user_groups: Option<Vec<String>> = None;
    for entry in entries {
        match entry.username.strip_prefix('@') {
            None => {
                if filters::wildmatch(entry.username.as_bytes(), username.as_bytes()) {
                    return Ok(Some(AuthMatch {
                        user: entry,
                        group: None,
                    }));
                }
            }
            Some(token) => {
                let resolved = match &user_groups {
                    Some(resolved) => resolved,
                    None => user_groups.insert(groups.groups_of(username)?),
                };
                if let Some(name) = resolved
                    .iter()
                    .find(|name| filters::wildmatch(token.as_bytes(), name.as_bytes()))
                {
                    return Ok(Some(AuthMatch {
                        user: entry,
                        group: Some(name.clone()),
                    }));
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Deterministic [`GroupMembership`] for hermetic `@group` tests. Maps each
    /// username to the groups it belongs to, so authorization does not depend on
    /// the host's `/etc/group`. This is the same direction upstream resolves
    /// (`getallgroups()` on the authenticating user), which is what lets a
    /// wildcard token like `@admin*` be matched against every one of the user's
    /// groups.
    struct MockGroups(HashMap<&'static str, Vec<&'static str>>);

    impl GroupMembership for MockGroups {
        fn groups_of(&self, user: &str) -> Result<Vec<String>, UserGroupsError> {
            Ok(self
                .0
                .get(user)
                .into_iter()
                .flatten()
                .map(|group| (*group).to_owned())
                .collect())
        }
    }

    /// A user database that cannot give usable groups for anyone.
    struct NoUsableGroups(fn() -> UserGroupsError);

    impl GroupMembership for NoUsableGroups {
        fn groups_of(&self, _user: &str) -> Result<Vec<String>, UserGroupsError> {
            Err((self.0)())
        }
    }

    /// A login whose groups are unknown must not get past an `@group:deny`
    /// rule to the `*` behind it. rsync 3.5.3 refuses it, for a failed lookup
    /// and for a name that is spelled differently from the account.
    #[test]
    fn unusable_groups_end_the_scan_at_the_group_rule() {
        let list = vec![
            AuthUser::with_access("@blocked".to_owned(), UserAccessLevel::Deny),
            AuthUser::new("*".to_owned()),
        ];
        let causes: [fn() -> UserGroupsError; 2] = [
            || UserGroupsError::NameDiffers,
            || UserGroupsError::Lookup(std::io::Error::other("no answer")),
        ];
        for cause in causes {
            assert!(authorize_auth_user(&list, "carol", &NoUsableGroups(cause)).is_err());
        }
    }

    /// Groups are looked up only when an `@group` token is reached, so a rule
    /// that names the user first still works without a usable group database.
    #[test]
    fn a_name_rule_before_the_group_rule_needs_no_groups() {
        let list = entries(&["carol", "@staff"]);
        let groups = NoUsableGroups(|| UserGroupsError::NameDiffers);
        let matched = authorize_auth_user(&list, "carol", &groups).unwrap();
        assert!(matched.is_some());
    }

    fn entries(tokens: &[&str]) -> Vec<AuthUser> {
        tokens
            .iter()
            .map(|token| AuthUser::new((*token).to_owned()))
            .collect()
    }

    /// The rule stored for an `auth users` value that names no one must let
    /// nobody in: not an empty username, not a user literally called `@`, and
    /// not a member of any group. Otherwise a list of separators would turn
    /// into an open module.
    #[test]
    fn nobody_rule_matches_no_user() {
        let list = [AuthUser::nobody()];
        let groups = MockGroups(HashMap::from([("alice", vec!["staff", "@"])]));
        for user in ["", "alice", "@", "*"] {
            assert!(
                authorize_auth_user(&list, user, &groups).unwrap().is_none(),
                "{user:?} was let in"
            );
        }
    }

    /// Exact literal tokens still authorize the named user and reject others,
    /// matching upstream's `wildmatch("bob", line)` for a metacharacter-free
    /// token.
    #[test]
    fn exact_token_authorizes_only_that_user() {
        let list = entries(&["bob"]);
        let groups = MockGroups(HashMap::new());
        assert!(
            authorize_auth_user(&list, "bob", &groups)
                .unwrap()
                .is_some()
        );
        assert!(
            authorize_auth_user(&list, "alice", &groups)
                .unwrap()
                .is_none()
        );
    }

    /// A wildcard token authorizes matching usernames and rejects the rest,
    /// mirroring upstream `wildmatch("user*", line)`.
    #[test]
    fn wildcard_token_matches_by_pattern() {
        let list = entries(&["user*"]);
        let groups = MockGroups(HashMap::new());
        assert!(
            authorize_auth_user(&list, "user1", &groups)
                .unwrap()
                .is_some()
        );
        assert!(
            authorize_auth_user(&list, "user-admin", &groups)
                .unwrap()
                .is_some()
        );
        assert!(
            authorize_auth_user(&list, "admin", &groups)
                .unwrap()
                .is_none()
        );
    }

    /// An exact `@group` token authorizes members of that group and rejects
    /// non-members. The resolved group name (not the token) is reported so the
    /// downstream secrets lookup keys off the concrete group, mirroring
    /// upstream's `auth_uid_groups[group_match]`.
    #[test]
    fn group_token_authorizes_members_only() {
        let list = entries(&["@wheel"]);
        let groups = MockGroups(HashMap::from([
            ("carol", vec!["wheel"]),
            ("dave", vec!["users", "wheel"]),
        ]));
        let carol = authorize_auth_user(&list, "carol", &groups)
            .unwrap()
            .expect("carol is in wheel");
        assert_eq!(carol.group.as_deref(), Some("wheel"));
        assert!(
            authorize_auth_user(&list, "dave", &groups)
                .unwrap()
                .is_some()
        );
        assert!(
            authorize_auth_user(&list, "mallory", &groups)
                .unwrap()
                .is_none()
        );
    }

    /// A wildcard `@group` token authorizes a user whose *own* group set
    /// contains a group matching the pattern, and rejects a user with no
    /// matching group. This is the core upstream behaviour: `wildmatch(tok+1,
    /// group_name)` over `getallgroups(user)`, so `@admin*` matches a member of
    /// `administrators` or `admin-team`. A literal `getgrnam("admin*")` would
    /// find nothing and wrongly deny - this test fails if the resolution
    /// regresses to that direction.
    #[test]
    fn wildcard_group_token_matches_users_groups() {
        let list = entries(&["@admin*"]);
        let groups = MockGroups(HashMap::from([
            ("alice", vec!["users", "administrators"]),
            ("bob", vec!["admin-team"]),
            ("mallory", vec!["users", "staff"]),
        ]));

        let alice = authorize_auth_user(&list, "alice", &groups)
            .unwrap()
            .expect("alice in administrators");
        // The concrete matched group, not the `admin*` pattern, is reported.
        assert_eq!(alice.group.as_deref(), Some("administrators"));

        let bob = authorize_auth_user(&list, "bob", &groups)
            .unwrap()
            .expect("bob in admin-team");
        assert_eq!(bob.group.as_deref(), Some("admin-team"));

        assert!(
            authorize_auth_user(&list, "mallory", &groups)
                .unwrap()
                .is_none()
        );
    }

    /// First match wins across a mixed list, and the matched entry's access
    /// level is the one returned, matching upstream's first-token-wins loop.
    #[test]
    fn first_match_wins_and_returns_matched_entry() {
        let list = vec![
            AuthUser::with_access("bob".to_owned(), UserAccessLevel::Deny),
            AuthUser::with_access("bob".to_owned(), UserAccessLevel::ReadWrite),
        ];
        let groups = MockGroups(HashMap::new());
        let matched = authorize_auth_user(&list, "bob", &groups)
            .unwrap()
            .expect("bob matches");
        assert_eq!(matched.user.access_level, UserAccessLevel::Deny);
        assert_eq!(matched.group, None);
    }

    /// A non-matching user against a mixed exact/wildcard/@group list is
    /// rejected outright.
    #[test]
    fn non_matching_user_is_rejected() {
        let list = entries(&["alice", "team*", "@staff"]);
        let groups = MockGroups(HashMap::from([("carol", vec!["staff"])]));
        assert!(
            authorize_auth_user(&list, "intruder", &groups)
                .unwrap()
                .is_none()
        );
    }

    /// On Windows, `auth users = @group` must admit a real member of a local
    /// group and reject a non-member. This exercises the production
    /// [`SystemGroupMembership`] against live `NetUserGetLocalGroups`
    /// resolution, guarding against a regression to the old empty-`Vec` stub
    /// that made every `@group` token dead on Windows.
    ///
    /// WHY the real resolver, not [`MockGroups`]: the mock proves the matching
    /// loop; only the system resolver proves the platform lookup actually
    /// returns the account's groups. The test provisions a throwaway local
    /// group containing the current user with `net localgroup`. Creating or
    /// populating a local group needs Administrator rights, so when the CI
    /// account lacks them the provisioning step fails and the test skips with a
    /// printed reason - it never passes silently.
    #[cfg(windows)]
    #[test]
    fn windows_group_token_admits_real_member() {
        use std::process::Command;

        let group = format!("ocrsync_test_grp_{}", std::process::id());
        let Ok(user) = std::env::var("USERNAME") else {
            eprintln!(
                "SKIP windows_group_token_admits_real_member: USERNAME is not set, cannot identify the current account"
            );
            return;
        };

        let delete = |g: &str| {
            let _ = Command::new("net")
                .args(["localgroup", g, "/delete"])
                .status();
        };

        // Provision: create the group. Denied without admin rights - skip.
        match Command::new("net")
            .args(["localgroup", &group, "/add"])
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => {
                eprintln!(
                    "SKIP windows_group_token_admits_real_member: cannot create local group (net localgroup /add exit {:?})",
                    status.code()
                );
                return;
            }
            Err(err) => {
                eprintln!(
                    "SKIP windows_group_token_admits_real_member: net.exe unavailable: {err}"
                );
                return;
            }
        }

        // Populate: add the current user. May also be denied - skip after
        // cleaning up the group we just created.
        let added = Command::new("net")
            .args(["localgroup", &group, &user, "/add"])
            .status();
        if !matches!(added, Ok(ref status) if status.success()) {
            delete(&group);
            eprintln!(
                "SKIP windows_group_token_admits_real_member: cannot add user to local group (exit {:?})",
                added.ok().and_then(|status| status.code())
            );
            return;
        }

        let token = format!("@{group}");
        let list = entries(&[token.as_str()]);
        let groups = SystemGroupMembership;

        let member = authorize_auth_user(&list, &user, &groups).unwrap();
        let non_member =
            authorize_auth_user(&list, "definitely_not_a_member_zzzz", &groups).unwrap();

        // Clean up before asserting so a failed assertion cannot leak the group.
        delete(&group);

        let member =
            member.expect("a real member of the local group must be admitted by the @group token");
        assert!(
            member
                .group
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(&group)),
            "the concrete matched group name must be reported, got {:?}",
            member.group
        );
        assert!(
            non_member.is_none(),
            "a non-member must not be admitted by the @group token"
        );
    }
}
