//! Cross-host ID remapping for named ACL entries.
//!
//! Named user/group ACL entries carry a sender-side numeric id on the wire.
//! On a cross-namespace transfer that id is meaningless on the receiver, so it
//! must be remapped through the same uid/gid id-list that file ownership uses,
//! plus any `--usermap`/`--groupmap` rules.
//!
//! [`AclIdMapper`] is an owned snapshot of that mapping state. It is built once
//! at receiver setup time from the received id-lists and the parsed mappings,
//! then shared (via `Arc`) with the disk-commit path that applies cached ACLs.
//!
//! # Upstream Reference
//!
//! - `uidlist.c:483-487` `recv_id_list()` calls `match_acl_ids()` after the
//!   uid/gid lists have been read so ACL ids are converted with the same table
//!   as file owners.
//! - `acls.c:1430-1451` `match_racl_ids()`/`match_acl_ids()` walk every named
//!   entry and replace `ida->id` with `match_uid(id)`/`match_gid(id)`.

use std::collections::HashMap;

use crate::id_lookup::{lookup_group_by_name, lookup_user_by_name};
#[cfg(unix)]
use crate::mapping::{GroupMapping, UserMapping};

/// Remaps sender-side ACL user/group ids to receiver-side ids.
///
/// The remap mirrors upstream `recv_add_id` (uidlist.c:243-294): the
/// `--usermap` / `--groupmap` rules are tried first, keyed on the sender's id
/// and the name the sender sent for it; only when no rule matches is the id
/// resolved through that name (the id-list snapshot, or a name sent inline
/// with the entry). When `numeric_ids` is set no name takes part and the rules
/// apply only where upstream calls `match_uid` / `match_gid` for an unnamed
/// entry (see [`AclIdMapper::with_numeric_scope`]).
#[derive(Clone, Debug, Default)]
pub struct AclIdMapper {
    /// Remote uid -> local uid snapshot from the received uid id-list.
    uid_map: HashMap<u32, u32>,
    /// Remote gid -> local gid snapshot from the received gid id-list.
    gid_map: HashMap<u32, u32>,
    /// Parsed `--usermap` rules, applied before the id-list.
    #[cfg(unix)]
    user_mapping: Option<UserMapping>,
    /// Parsed `--groupmap` rules, applied before the id-list.
    #[cfg(unix)]
    group_mapping: Option<GroupMapping>,
    /// Remote uid -> name the sender listed for it in the uid id-list.
    #[cfg(unix)]
    uid_names: HashMap<u32, Vec<u8>>,
    /// Remote gid -> name the sender listed for it in the gid id-list.
    #[cfg(unix)]
    gid_names: HashMap<u32, Vec<u8>>,
    /// When set, the id-list is skipped (upstream `numeric_ids`).
    numeric_ids: bool,
    /// The transfer uses incremental recursion (upstream `inc_recurse`).
    inc_recurse: bool,
    /// Upstream `am_root != 0` on the receiver.
    am_root: bool,
}

impl AclIdMapper {
    /// Builds a mapper from id-list snapshots and the parsed mappings.
    ///
    /// `uid_map`/`gid_map` are the remote->local tables from the received
    /// uid/gid id-lists (see [`crate`]'s receiver id-list handling). Pass empty
    /// maps when no id-list was received; the `--usermap`/`--groupmap` rules and
    /// the numeric-id fallback still apply.
    #[cfg(unix)]
    #[must_use]
    pub fn new(
        uid_map: HashMap<u32, u32>,
        gid_map: HashMap<u32, u32>,
        user_mapping: Option<UserMapping>,
        group_mapping: Option<GroupMapping>,
        numeric_ids: bool,
    ) -> Self {
        Self {
            uid_map,
            gid_map,
            user_mapping,
            group_mapping,
            uid_names: HashMap::new(),
            gid_names: HashMap::new(),
            numeric_ids,
            inc_recurse: false,
            am_root: false,
        }
    }

    /// Sets the names the sender listed in its uid/gid id-lists, which the
    /// `--usermap` / `--groupmap` name rules match against.
    #[cfg(unix)]
    #[must_use]
    pub fn with_names(
        mut self,
        uid_names: HashMap<u32, Vec<u8>>,
        gid_names: HashMap<u32, Vec<u8>>,
    ) -> Self {
        self.uid_names = uid_names;
        self.gid_names = gid_names;
        self
    }

    /// Sets the state that decides whether a numeric transfer still maps an
    /// unnamed ACL id through `--usermap` / `--groupmap`.
    ///
    /// upstream: acls.c:945-951 recv_ida_entries() - under incremental
    /// recursion a user id is matched only for `!numeric_ids` and a group id
    /// for `!am_root || !numeric_ids`; otherwise uidlist.c:485-486
    /// recv_id_list() runs match_acl_ids() for `numeric_ids && (usermap ||
    /// groupmap)` on both kinds.
    #[must_use]
    pub const fn with_numeric_scope(mut self, inc_recurse: bool, am_root: bool) -> Self {
        self.inc_recurse = inc_recurse;
        self.am_root = am_root;
        self
    }

    /// Builds a mapper from id-list snapshots (non-Unix: no `--usermap`).
    #[cfg(not(unix))]
    #[must_use]
    pub fn new(uid_map: HashMap<u32, u32>, gid_map: HashMap<u32, u32>, numeric_ids: bool) -> Self {
        Self {
            uid_map,
            gid_map,
            numeric_ids,
            inc_recurse: false,
            am_root: false,
        }
    }

    /// Remaps a named-user ACL id to the local uid.
    ///
    /// `wire_name` is the name the sender sent inline with this entry, which
    /// happens only under incremental recursion (acls.c:827-831).
    #[must_use]
    pub fn map_uid(&self, id: u32, wire_name: Option<&[u8]>) -> u32 {
        #[cfg(unix)]
        let rules = |name: Option<&[u8]>| {
            self.user_mapping
                .as_ref()
                .and_then(|m| m.map_uid_named(id, name, self.numeric_ids).ok().flatten())
        };
        #[cfg(not(unix))]
        let rules = |_: Option<&[u8]>| None;
        // upstream: acls.c:946 - an incremental numeric transfer never matches
        // an unnamed user id.
        let skip = self.numeric_ids && self.inc_recurse;
        #[cfg(unix)]
        let listed = self.uid_names.get(&id).map(Vec::as_slice);
        #[cfg(not(unix))]
        let listed = None;
        self.map_id(id, wire_name, skip, listed, &self.uid_map, rules, |name| {
            lookup_user_by_name(name).ok().flatten()
        })
    }

    /// Remaps a named-group ACL id to the local gid.
    ///
    /// `wire_name` is as for [`Self::map_uid`].
    #[must_use]
    pub fn map_gid(&self, id: u32, wire_name: Option<&[u8]>) -> u32 {
        #[cfg(unix)]
        let rules = |name: Option<&[u8]>| {
            self.group_mapping
                .as_ref()
                .and_then(|m| m.map_gid_named(id, name, self.numeric_ids).ok().flatten())
        };
        #[cfg(not(unix))]
        let rules = |_: Option<&[u8]>| None;
        // upstream: acls.c:949 - an incremental numeric transfer matches an
        // unnamed group id only when not root.
        let skip = self.numeric_ids && self.inc_recurse && self.am_root;
        #[cfg(unix)]
        let listed = self.gid_names.get(&id).map(Vec::as_slice);
        #[cfg(not(unix))]
        let listed = None;
        self.map_id(id, wire_name, skip, listed, &self.gid_map, rules, |name| {
            lookup_group_by_name(name).ok().flatten()
        })
    }

    /// Shared body of [`Self::map_uid`] / [`Self::map_gid`].
    #[allow(clippy::too_many_arguments)]
    fn map_id(
        &self,
        id: u32,
        wire_name: Option<&[u8]>,
        skip_unnamed: bool,
        listed: Option<&[u8]>,
        resolved: &HashMap<u32, u32>,
        rules: impl Fn(Option<&[u8]>) -> Option<u32>,
        by_name: impl Fn(&[u8]) -> Option<u32>,
    ) -> u32 {
        if let Some(name) = wire_name {
            // upstream: acls.c:940-943 recv_user_name()/recv_group_name() ->
            // recv_add_id(); a daemon-forced numeric receiver drops the name
            // (uidlist.c:426-429), and a numeric sender sends none.
            let name = (!self.numeric_ids).then_some(name);
            if let Some(mapped) = rules(name) {
                return mapped;
            }
            // upstream: uidlist.c:273-281 - resolve a non-empty name for a
            // non-zero id, else keep the id.
            return name
                .filter(|name| !name.is_empty() && id != 0)
                .and_then(by_name)
                .unwrap_or(id);
        }
        if skip_unnamed {
            return id;
        }
        if self.numeric_ids {
            // upstream: uidlist.c:485-486 match_acl_ids() - no id-list and no
            // name under numeric ids, so only a rule can change the id.
            return rules(None).unwrap_or(id);
        }
        // upstream: uidlist.c:297-315 match_uid()/match_gid() - the id-list
        // node was built by recv_add_id(), which tries the rules on the
        // sender's id and listed name before resolving that name.
        rules(listed).unwrap_or_else(|| resolved.get(&id).copied().unwrap_or(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mapper(uid: HashMap<u32, u32>, gid: HashMap<u32, u32>, numeric: bool) -> AclIdMapper {
        AclIdMapper::new(uid, gid, None, None, numeric)
    }

    #[cfg(not(unix))]
    fn mapper(uid: HashMap<u32, u32>, gid: HashMap<u32, u32>, numeric: bool) -> AclIdMapper {
        AclIdMapper::new(uid, gid, numeric)
    }

    #[test]
    fn id_list_remaps_named_user_across_namespaces() {
        // WHY: a cross-host `-A` transfer carries the sender-side uid (1000). If
        // the receiver applied it verbatim the ACL would land on whatever user
        // owns uid 1000 locally. The id-list (built from the wire uid list where
        // "alice" resolved to 2000) must remap 1000 -> 2000, mirroring upstream
        // match_acl_ids/match_uid (acls.c:1439, uidlist.c:297).
        let mut uid = HashMap::new();
        uid.insert(1000u32, 2000u32);
        let m = mapper(uid, HashMap::new(), false);
        assert_eq!(m.map_uid(1000, None), 2000);
    }

    #[test]
    fn id_list_remaps_named_group_across_namespaces() {
        let mut gid = HashMap::new();
        gid.insert(1000u32, 2000u32);
        let m = mapper(HashMap::new(), gid, false);
        assert_eq!(m.map_gid(1000, None), 2000);
    }

    #[test]
    fn unmapped_id_passes_through() {
        // WHY: upstream recv_add_id falls back to `id2 = id` (uidlist.c:282) for
        // ids not in the list, so the raw wire id must survive rather than being
        // dropped or zeroed.
        let m = mapper(HashMap::new(), HashMap::new(), false);
        assert_eq!(m.map_uid(4242, None), 4242);
        assert_eq!(m.map_gid(4242, None), 4242);
    }

    #[test]
    fn numeric_ids_disables_remap() {
        // WHY: upstream recv_id_list is guarded by `numeric_ids <= 0`; with
        // --numeric-ids no id-list is exchanged and ACL ids stay numeric.
        let mut uid = HashMap::new();
        uid.insert(1000u32, 2000u32);
        let m = mapper(uid, HashMap::new(), true);
        assert_eq!(m.map_uid(1000, None), 1000);
    }

    #[test]
    #[cfg(unix)]
    fn numeric_ids_still_applies_usermap_and_groupmap() {
        // WHY: rsync 3.5.2 keeps --usermap/--groupmap for ACL ids under
        // --numeric-ids, but only where it calls match_uid/match_gid on an
        // unnamed entry: without incremental recursion both kinds
        // (uidlist.c:485-486), with it never the user id and the group id only
        // when not root (acls.c:946-950). Measured live on 3.5.2: a non-root
        // incremental push maps group 4002->4012 but keeps user 4001; root
        // keeps both; --no-inc-recursive maps both.
        let mapper = |inc_recurse, am_root, usermap, groupmap| {
            let mut uid = HashMap::new();
            uid.insert(1000u32, 2000u32);
            AclIdMapper::new(
                uid,
                HashMap::new(),
                Some(UserMapping::parse(usermap).unwrap()),
                Some(GroupMapping::parse(groupmap).unwrap()),
                true,
            )
            .with_numeric_scope(inc_recurse, am_root)
        };
        for am_root in [false, true] {
            let flat = mapper(false, am_root, "1000:5000", "*:6000");
            assert_eq!(
                flat.map_uid(1000, None),
                5000,
                "numeric usermap rule keys on the raw id"
            );
            assert_eq!(
                flat.map_uid(1001, None),
                1001,
                "no rule and no id-list under numeric ids"
            );
            assert_eq!(flat.map_gid(77, None), 6000, "`*` matches the empty name");
            let named = mapper(false, am_root, "root:5000", "root:6000");
            assert_eq!(
                named.map_uid(0, None),
                0,
                "a name rule never matches without a name"
            );
            assert_eq!(
                named.map_gid(0, None),
                0,
                "a name rule never matches without a name"
            );
            let inc = mapper(true, am_root, "1000:5000", "77:6000");
            assert_eq!(
                inc.map_uid(1000, None),
                1000,
                "incremental: user id is never matched"
            );
            let want_gid = if am_root { 77 } else { 6000 };
            assert_eq!(
                inc.map_gid(77, None),
                want_gid,
                "incremental: group id matched unless root"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn usermap_and_groupmap_key_on_the_sender_id_and_name_before_resolution() {
        // WHY: rsync 3.5.2's recv_add_id (uidlist.c:243-294) tries the
        // --usermap/--groupmap rules on the SENDER's id and the name it sent,
        // and only then resolves that name locally. Keying the rules on the
        // already-resolved local id instead makes a sender-id rule miss (the
        // ACL lands on the name-resolved account) and lets a rule written for a
        // local id hijack a different sender id.
        let mut ids = HashMap::new();
        ids.insert(1500u32, 1001u32);
        let mut names = HashMap::new();
        names.insert(1500u32, b"alice".to_vec());
        let listed = |usermap, groupmap| {
            AclIdMapper::new(
                ids.clone(),
                ids.clone(),
                Some(UserMapping::parse(usermap).unwrap()),
                Some(GroupMapping::parse(groupmap).unwrap()),
                false,
            )
            .with_names(names.clone(), names.clone())
        };
        let m = listed("1500:7000", "1500:8000");
        assert_eq!(m.map_uid(1500, None), 7000, "rule on the sender uid wins");
        assert_eq!(m.map_gid(1500, None), 8000, "rule on the sender gid wins");
        let m = listed("alice:7001", "alice:8001");
        assert_eq!(
            m.map_uid(1500, None),
            7001,
            "name rule matches the listed name"
        );
        assert_eq!(
            m.map_gid(1500, None),
            8001,
            "name rule matches the listed name"
        );
        let m = listed("1001:7002", "1001:8002");
        assert_eq!(
            m.map_uid(1500, None),
            1001,
            "a rule on the local uid does not apply"
        );
        assert_eq!(
            m.map_gid(1500, None),
            1001,
            "a rule on the local gid does not apply"
        );

        // Under incremental recursion the name arrives inline with the entry.
        let inline = |usermap, numeric| {
            AclIdMapper::new(
                HashMap::new(),
                HashMap::new(),
                Some(UserMapping::parse(usermap).unwrap()),
                None,
                numeric,
            )
            .with_numeric_scope(true, false)
        };
        let m = inline("alice:7003", false);
        assert_eq!(m.map_uid(1500, Some(b"alice")), 7003, "inline name rule");
        assert_eq!(m.map_uid(1500, None), 1500, "no name, no rule, no id-list");
        // A daemon-forced numeric receiver still runs recv_add_id for a named
        // entry but without the name (uidlist.c:426-429).
        let m = inline("1500:7004", true);
        assert_eq!(
            m.map_uid(1500, Some(b"alice")),
            7004,
            "id rule on a named entry"
        );
        let m = inline("alice:7005", true);
        assert_eq!(m.map_uid(1500, Some(b"alice")), 1500, "the name is dropped");
    }

    #[test]
    fn inline_name_resolves_locally_when_no_rule_matches() {
        // WHY: recv_add_id resolves a non-empty name for a non-zero id when no
        // rule matched (uidlist.c:273-281). "root" is uid/gid 0 on every Unix
        // receiver, so a sender id paired with it must land on 0, while id 0
        // itself and an unknown name keep the sender id.
        let m = mapper(HashMap::new(), HashMap::new(), false).with_numeric_scope(true, false);
        if crate::id_lookup::lookup_user_by_name(b"root")
            .ok()
            .flatten()
            == Some(0)
        {
            assert_eq!(m.map_uid(4242, Some(b"root")), 0);
        }
        assert_eq!(m.map_uid(0, Some(b"no-such-user-oc")), 0);
        assert_eq!(m.map_uid(4242, Some(b"no-such-user-oc")), 4242);
        assert_eq!(m.map_uid(4242, Some(b"")), 4242);
    }
}
