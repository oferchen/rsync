/// Normalises an `auth digest` value into a module's digest floor.
///
/// An empty value is the same state as an absent directive: upstream guards the
/// whole check with `if (min_digest && *min_digest)` (authenticate.c:313-314),
/// so `auth digest =` imposes no floor. Collapsing it to `None` here leaves the
/// enforcement site one `Option` to reason about instead of a second
/// present-but-empty state that every caller would have to remember.
///
/// The name is deliberately NOT resolved to a digest here; see
/// `ModuleDefinition::auth_digest` for why that has to happen per connection.
fn normalize_auth_digest(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Splits a daemon config list value the way upstream's `conf_strtok` does.
///
/// upstream: `util1.c:1029 conf_strtok()`. It has TWO modes, selected by the
/// value itself:
///
/// - the value starts (after leading whitespace) with `,` - split on COMMAS
///   ALONE, trimming each token's surrounding whitespace, so a single entry may
///   CONTAIN spaces;
/// - otherwise - split on `" ,\t\r\n"`, i.e. whitespace as well as commas.
///
/// The leading comma is the documented opt-in for entries containing spaces,
/// which is how a group name with a space is written. Upstream states the
/// consequence of getting this wrong at `authenticate.c:350`: splitting such an
/// entry on whitespace "tore such an entry apart, so the rule the admin wrote
/// never matched and a rule they never wrote appeared from its tail" - a
/// false DENY and a false ALLOW at once.
///
/// ⚠ SCOPE: upstream routes exactly TWO directives through `conf_strtok` -
/// `auth users` (authenticate.c:356) and `gid` (clientserver.c:844, :861).
/// Everything else keeps its own splitter; in particular `hosts allow` /
/// `hosts deny` use a plain `strtok(list2, " ,\t")` at `access.c:270` with NO
/// leading-comma mode. Do not widen this helper to those directives - that
/// would introduce a divergence rather than remove one.
fn conf_split(value: &str) -> Vec<&str> {
    let trimmed = value.trim_start();
    let separators: &[char] = if trimmed.starts_with(',') {
        &[',']
    } else {
        &[',', ' ', '\t', '\r', '\n']
    };

    trimmed
        .split(separators)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect()
}

/// Parses an `auth users` value into its ordered rules.
///
/// Every token becomes a rule, in order and in its original case: upstream
/// tries each token against the connecting user with the case-sensitive
/// `wildmatch` and stops at the first hit (authenticate.c:351-402), so
/// `B*:rw b*:deny *` denies `bob`. Folding or de-duplicating names would drop
/// the rule that decides. Group references using `@group` syntax are stored verbatim and resolved to
/// membership at authentication time (see `authorize_auth_user`), matching
/// upstream `auth_server`.
///
/// # Access Level Suffixes
///
/// A name ends at its first `:`; see [`parse_access_suffix`] for how the text
/// after it selects read-only, read-write or deny.
///
/// # Group Tokens
///
/// Entries starting with `@` name a system group. The token is kept verbatim
/// (`@group`) and, at authentication time, authorizes any connecting user who
/// is a member of that group. This mirrors upstream `auth_server`, which
/// resolves group membership per authenticating user rather than expanding the
/// group to a fixed member list at config load.
///
/// # Examples
///
/// ```text
/// auth users = alice:rw, @staff:ro, bob:deny, charlie
/// ```
///
/// - alice has read-write access
/// - all members of @staff have read-only access
/// - bob is denied access
/// - charlie has default access (uses module settings)
pub(crate) fn parse_auth_user_list(value: &str) -> Vec<AuthUser> {
    // upstream: authenticate.c:297-298 - an empty value lets anyone in.
    if value.is_empty() {
        return Vec::new();
    }

    // upstream: authenticate.c:351 iterates this value with conf_strtok(), so a
    // leading comma opts the whole list into comma-only splitting and an entry
    // may then contain spaces (e.g. a group name like `@domain admins`). Each
    // token is kept verbatim (including `@group`) and matched at auth time.
    let rules: Vec<AuthUser> = conf_split(value)
        .into_iter()
        .map(|entry| {
            let (name, access_level) = parse_access_suffix(entry);
            AuthUser::with_access(name.to_owned(), access_level)
        })
        .collect();

    // A value made only of separators still demands a login, and no rule can
    // match it: every attempt ends in "no matching rule" (authenticate.c:406).
    if rules.is_empty() {
        return vec![AuthUser::nobody()];
    }
    rules
}

/// Splits an `auth users` token into its name and access level.
///
/// upstream: authenticate.c:354-366. The name ends at the FIRST `:`. Only the
/// first letter after it is read (`d` for deny), or the first two for `ro` and
/// `rw`, each case-insensitively, so `:Deny`, `:d` and `:RO` all take effect.
/// Any other text leaves the default access, but the name is still cut at the
/// colon.
fn parse_access_suffix(entry: &str) -> (&str, UserAccessLevel) {
    let Some((name, opts)) = entry.split_once(':') else {
        return (entry, UserAccessLevel::Default);
    };
    let mut letters = opts.bytes().map(|byte| byte.to_ascii_lowercase());
    let level = match (letters.next(), letters.next()) {
        (Some(b'd'), _) => UserAccessLevel::Deny,
        (Some(b'r'), Some(b'o')) => UserAccessLevel::ReadOnly,
        (Some(b'r'), Some(b'w')) => UserAccessLevel::ReadWrite,
        _ => UserAccessLevel::Default,
    };
    (name, level)
}

/// Splits a `refuse options` value into its rules.
///
/// upstream: options.c:1079-1093 set_refuse_options(). The only separator is
/// the space character, and every token is applied in order with the last
/// match winning, so `delete !delete delete` refuses `--delete`. Tokens keep
/// their case because the rules are matched with the case-sensitive
/// `wildmatch` (options.c:1000-1001): `H` names `--hard-links`, not `-h`. A
/// comma or tab is part of its token, as it is upstream.
pub(crate) fn parse_refuse_option_list(value: &str) -> Vec<String> {
    value
        .split(' ')
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Classification of a boolean directive value, mirroring the branches of
/// upstream `loadparm.c:set_boolean()`.
enum BooleanDirective {
    /// A concrete `true`/`false` value.
    Value(bool),
    /// The P_BOOL3 `unset`/`-1` tri-state (only recognized when unset is
    /// allowed).
    Unset,
    /// A value that `set_boolean()` rejects as badly formed.
    Malformed,
}

/// Classifies a boolean directive value the way upstream `set_boolean()` does.
///
/// upstream: loadparm.c:482-495. Accepts only `yes`/`true`/`1` and
/// `no`/`false`/`0` (case-insensitive); when `allow_unset` is set (P_BOOL3
/// params) also accepts `unset`/`-1` as a tri-state. Upstream does NOT accept
/// `on`/`off`.
fn classify_boolean_directive(value: &str, allow_unset: bool) -> BooleanDirective {
    match value.trim().to_ascii_lowercase().as_str() {
        "yes" | "true" | "1" => BooleanDirective::Value(true),
        "no" | "false" | "0" => BooleanDirective::Value(false),
        "unset" | "-1" if allow_unset => BooleanDirective::Unset,
        _ => BooleanDirective::Malformed,
    }
}

/// Parses a strict (non-tri-state) boolean directive value.
///
/// Mirrors the P_BOOL branch of upstream `loadparm.c:set_boolean()`: accepts
/// `yes`/`true`/`1` and `no`/`false`/`0` (case-insensitive) and nothing else.
/// Notably upstream does NOT accept `on`/`off`, so neither do we. Returns
/// `None` for any unrecognized value.
pub(crate) fn parse_boolean_directive(value: &str) -> Option<bool> {
    match classify_boolean_directive(value, false) {
        BooleanDirective::Value(flag) => Some(flag),
        BooleanDirective::Unset | BooleanDirective::Malformed => None,
    }
}

/// Applies upstream `set_boolean()`/`do_parameter()` semantics to a boolean
/// directive, reporting malformed values without aborting the config load.
///
/// `allow_unset` selects the P_BOOL3 tri-state (`unset`/`-1`). Returns
/// `Some(flag)` for a concrete value. Returns `None` when the value is the
/// BOOL3 `unset` tri-state (leave the setting unconfigured) or is malformed.
///
/// upstream: loadparm.c:537-543 - `do_parameter()` calls `set_boolean()` and
/// ignores its failure return, so a badly formed boolean only warns
/// (loadparm.c:491) and the directive's previous default is retained rather
/// than aborting the load.
pub(crate) fn apply_bool3_directive(
    value: &str,
    directive: &str,
    path: &Path,
    line_number: usize,
) -> Option<Option<bool>> {
    // upstream: loadparm.c set_boolean(pb, value, True) - `unset`/`-1` stores
    // Unset, which a section keeps rather than inheriting a copied value.
    match classify_boolean_directive(value, true) {
        BooleanDirective::Unset => Some(None),
        _ => apply_boolean_directive(value, true, directive, path, line_number).map(Some),
    }
}

/// Applies a boolean directive value, warning on a malformed one.
///
/// See [`apply_bool3_directive`] for the P_BOOL3 parameters, whose `unset`
/// is a value of its own.
pub(crate) fn apply_boolean_directive(
    value: &str,
    allow_unset: bool,
    directive: &str,
    path: &Path,
    line_number: usize,
) -> Option<bool> {
    match classify_boolean_directive(value, allow_unset) {
        BooleanDirective::Value(flag) => Some(flag),
        BooleanDirective::Unset => None,
        BooleanDirective::Malformed => {
            eprintln!(
                "warning: badly formed boolean in configuration file: '{value}' for '{directive}' in '{}' line {} [daemon={}]",
                path.display(),
                line_number,
                env!("CARGO_PKG_VERSION"),
            );
            None
        }
    }
}

/// Strips trailing `/` characters from a `P_PATH` value, keeping at least one
/// character.
///
/// upstream: loadparm.c:562-569 `case P_PATH` - `while (len > 1 && ptr[len-1] ==
/// '/') len--`, so `/srv/data/` is stored as `/srv/data`, `//` becomes `/`, and
/// a bare `/` is left unchanged. Applied to the `path` and `temp dir` directives.
pub(crate) fn strip_trailing_slashes(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut len = bytes.len();
    while len > 1 && bytes[len - 1] == b'/' {
        len -= 1;
    }
    value[..len].to_string()
}

/// Parses the leading integer of a config value the way C `atoi()` does.
///
/// upstream: loadparm.c:550-552 stores `atoi(parmvalue)` for P_INTEGER
/// directives. `atoi` skips leading whitespace, reads an optional sign followed
/// by the leading run of decimal digits, and stops at the first non-digit (so
/// `"5x"` yields `5`). It yields `0` when no digits are present. Overflow
/// saturates to the `i32` range rather than invoking C's undefined behaviour.
pub(crate) fn parse_atoi(value: &str) -> i32 {
    let bytes = value.trim_start().as_bytes();
    let mut index = 0;
    let negative = match bytes.first() {
        Some(b'+') => {
            index = 1;
            false
        }
        Some(b'-') => {
            index = 1;
            true
        }
        _ => false,
    };

    let mut magnitude: i64 = 0;
    while let Some(&byte) = bytes.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        magnitude = magnitude
            .saturating_mul(10)
            .saturating_add(i64::from(byte - b'0'));
        index += 1;
    }

    let signed = if negative { -magnitude } else { magnitude };
    signed.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Parses a numeric identifier (uid/gid) from a config value.
pub(crate) fn parse_numeric_identifier(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    trimmed.parse().ok()
}

/// Resolves an rsyncd.conf `uid` directive to a numeric uid.
///
/// Accepts either a numeric id or a username. An all-digits value parses
/// directly as a numeric id; any other non-empty value is resolved through the
/// local NSS database (`getpwnam`). Returns `None` for an empty value or a name
/// that does not resolve, so the caller emits the same `invalid uid '<value>'`
/// config error it already produced for a bad numeric id.
///
/// upstream: uidlist.c:144 `user_to_uid()` called with `num_ok = True`
/// (clientserver.c:835 `rsync_module()`) - a value made only of digits is `id_parse()`d, any
/// other value goes through `getpwnam()`.
pub(crate) fn parse_uid_setting(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return parse_numeric_identifier(trimmed);
    }

    metadata::id_lookup::lookup_user_by_name(trimmed.as_bytes())
        .ok()
        .flatten()
}

/// Parses a module `gid` directive into a [`GidSetting`].
///
/// Accepts a whitespace- or comma-separated list of numeric gids. A leading
/// `*` requests every group the target user belongs to; it must appear first,
/// and any following tokens are extra explicit gids.
///
/// upstream: clientserver.c:848-879 `rsync_module()` splits `lp_gid()` with
/// `conf_strtok`; `*` triggers `want_all_groups`, and each remaining token is
/// added via `add_a_group`. The whole list is later installed with
/// `setgroups`, clearing inherited supplementary groups.
pub(crate) fn parse_gid_setting(value: &str) -> Result<GidSetting, String> {
    // upstream: clientserver.c:848 and :861 walk this value with conf_strtok(),
    // the same splitter `auth users` uses - so `gid = ,domain users` names ONE
    // group containing a space, not two groups.
    let mut tokens = conf_split(value).into_iter();

    let Some(first) = tokens.next() else {
        return Err("directive is empty".to_owned());
    };

    let all_groups = first == "*";
    let mut extra = Vec::new();
    if !all_groups {
        extra.push(parse_gid_token(first)?);
    }

    for token in tokens {
        if token == "*" {
            return Err("'*' must be the first entry in the list".to_owned());
        }
        extra.push(parse_gid_token(token)?);
    }

    if all_groups {
        Ok(GidSetting::AllUserGroups { extra })
    } else {
        Ok(GidSetting::List(extra))
    }
}

/// Returns the `gid` token upstream's rsync_module() refuses first.
///
/// upstream: clientserver.c:848-874 walks the list with conf_strtok(); a `*`
/// is honoured only as the first entry, and every other token goes through
/// add_a_group(), which replies `@ERROR: invalid gid <token>` for the first
/// one group_to_gid() cannot resolve (a later `*` included). Only called for a
/// value `parse_gid_setting` rejected.
fn rejected_gid_token(value: &str) -> String {
    conf_split(value)
        .into_iter()
        .enumerate()
        .find(|(index, token)| {
            if *token == "*" {
                *index > 0
            } else {
                parse_gid_token(token).is_err()
            }
        })
        .map_or_else(|| value.to_owned(), |(_, token)| token.to_owned())
}

/// Parses a single gid token, accepting either a numeric id or a group name.
///
/// An all-digits token parses directly as a numeric gid; any other token is
/// resolved through the local NSS database (`getgrnam`). An unresolvable token
/// is an error, matching the config value rejection upstream performs.
///
/// upstream: uidlist.c:170 `group_to_gid()` called with `num_ok = True`
/// (clientserver.c:701 `add_a_group()`) - a digits-only token is `id_parse()`d,
/// any other token goes through `getgrnam()`.
fn parse_gid_token(token: &str) -> Result<u32, String> {
    if token.bytes().all(|byte| byte.is_ascii_digit()) {
        return token
            .parse::<u32>()
            .map_err(|_| format!("'{token}' is not a valid gid"));
    }

    metadata::id_lookup::lookup_group_by_name(token.as_bytes())
        .ok()
        .flatten()
        .ok_or_else(|| format!("'{token}' is not a valid group name or gid"))
}

/// Parses a timeout directive value in seconds.
///
/// upstream: `timeout` is a P_INTEGER directive (daemon-parm.txt:52), so the
/// value is read with `atoi()` leniency: a leading integer is parsed and
/// trailing non-digits are tolerated. A non-positive result (including an
/// empty or non-numeric value, which `atoi` maps to `0`) disables the timeout,
/// yielding `Some(None)`; a positive value yields `Some(Some(n))`. Never
/// returns `None`.
pub(crate) fn parse_timeout_seconds(value: &str) -> Option<Option<NonZeroU64>> {
    let seconds = parse_atoi(value).max(0) as u64;
    if seconds == 0 {
        Some(None)
    } else {
        Some(NonZeroU64::new(seconds))
    }
}

/// Parses a max-connections directive value.
///
/// upstream: `max connections` is a P_INTEGER directive (daemon-parm.txt:50),
/// so the value is read with `atoi()` leniency: a leading integer is parsed and
/// trailing non-digits are tolerated. A zero result (including an empty or
/// non-numeric value, which `atoi` maps to `0`) means unlimited and a positive
/// result is a slot count. A negative value disables the module - upstream's
/// slot scan in connection.c:39 `claim_connection()` never runs, so every connection
/// is refused - so the sign is preserved rather than clamped. Never returns
/// `None`.
pub(crate) fn parse_max_connections_directive(value: &str) -> Option<MaxConnections> {
    Some(MaxConnections::from_configured(parse_atoi(value)))
}

#[cfg(test)]
mod conf_strtok_tests {
    use super::*;

    // upstream: util1.c:1029 conf_strtok() - a value NOT starting with a comma
    // splits on `" ,\t\r\n"`, so whitespace separates entries.
    #[test]
    fn without_a_leading_comma_whitespace_separates_entries() {
        assert_eq!(conf_split("alice bob"), ["alice", "bob"]);
        assert_eq!(conf_split("alice, bob"), ["alice", "bob"]);
        assert_eq!(conf_split("alice\tbob\r\ncarol"), ["alice", "bob", "carol"]);
    }

    // The documented opt-in: a LEADING COMMA switches to comma-only splitting
    // so an entry may contain spaces. This is how a group name with a space is
    // written, and splitting it on whitespace is CVE-2026-70463.
    #[test]
    fn a_leading_comma_switches_to_comma_only_splitting() {
        assert_eq!(conf_split(",domain admins"), ["domain admins"]);
        assert_eq!(
            conf_split(",domain admins,backup operators"),
            ["domain admins", "backup operators"]
        );
        // Leading whitespace before the comma still selects comma-only mode -
        // upstream skips it with `while (isSpace(str)) str++` before the test.
        assert_eq!(conf_split("  ,domain admins"), ["domain admins"]);
    }

    // The security consequence, stated as a test: whitespace splitting produces
    // BOTH a rule the admin never wrote AND loses the one they did.
    #[test]
    fn comma_only_mode_neither_invents_nor_loses_an_entry() {
        let entries = conf_split(",domain admins");
        assert!(
            !entries.contains(&"admins"),
            "invented an entry from the tail of a spaced name"
        );
        assert!(
            entries.contains(&"domain admins"),
            "lost the entry the admin actually wrote"
        );
    }

    #[test]
    fn empty_and_blank_values_yield_no_entries() {
        assert!(conf_split("").is_empty());
        assert!(conf_split("   ").is_empty());
        assert!(conf_split(",").is_empty());
        assert!(conf_split(" , ,  ").is_empty());
    }

    #[test]
    fn auth_users_honours_the_leading_comma_form() {
        let users = parse_auth_user_list(",domain admins,alice");
        let names: Vec<&str> = users.iter().map(|u| u.username.as_str()).collect();
        assert_eq!(names, ["domain admins", "alice"]);
    }

    #[test]
    fn auth_users_without_a_leading_comma_still_splits_on_whitespace() {
        let users = parse_auth_user_list("alice bob");
        let names: Vec<&str> = users.iter().map(|u| u.username.as_str()).collect();
        assert_eq!(names, ["alice", "bob"]);
    }

    // The SECOND conf_strtok consumer. Enumerating upstream's sites is the
    // point: fixing `auth users` alone would have left `gid` divergent.
    #[test]
    fn gid_honours_the_leading_comma_form() {
        // A spaced group name cannot resolve on the test host, so assert the
        // SPLIT by observing that exactly one unresolvable token is reported -
        // two tokens would name `admins` separately.
        let err = parse_gid_setting(",no such group zz").expect_err("unresolvable group");
        assert!(
            err.contains("no such group zz"),
            "gid split the spaced name apart: {err}"
        );
    }

    #[test]
    fn gid_star_must_still_be_first_under_comma_only_mode() {
        let err = parse_gid_setting(",0,*").expect_err("'*' after another entry is invalid");
        assert!(err.contains("must be the first entry"), "unexpected: {err}");
    }
}
