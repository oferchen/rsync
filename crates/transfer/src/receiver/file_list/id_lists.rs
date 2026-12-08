//! UID/GID name-to-ID mapping list reception.
//!
//! Translates remote user/group names from the sender into local numeric IDs
//! using the platform's user database. On non-Unix platforms the lists are
//! still consumed from the wire, but all lookups return `None`, mirroring
//! upstream rsync's effective `--numeric-ids` behaviour on those targets.

use std::io::{self, Read};

use protocol::CompatibilityFlags;

#[cfg(unix)]
use metadata::id_lookup::{
    lookup_group_by_name, lookup_user_by_name, no_id_unless_converter_failed,
};

use super::super::ReceiverContext;

impl ReceiverContext {
    /// Reads UID/GID name-to-ID mapping lists from the sender.
    ///
    /// When `--numeric-ids` is not set, the sender transmits name mappings so the
    /// receiver can translate remote user/group names to local numeric IDs. When
    /// `--numeric-ids` is set, no mappings are sent and numeric IDs are used as-is.
    ///
    /// # Wire Format
    ///
    /// Each list contains `(varint id, byte name_len, name_bytes)*` tuples terminated
    /// by `varint 0`. With `ID0_NAMES` compat flag, an additional name for id=0
    /// follows the terminator.
    ///
    /// # Upstream Reference
    ///
    /// - `uidlist.c:462-497` - `recv_id_list()`
    /// - Condition: `(preserve_uid || preserve_acls) && numeric_ids <= 0`
    #[cfg(unix)]
    pub(crate) fn receive_id_lists<R: Read + ?Sized>(&mut self, reader: &mut R) -> io::Result<()> {
        // upstream: uidlist.c:467,475 - the name-list is read for `numeric_ids
        // <= 0`. Only an explicit client --numeric-ids (`> 0`) skips the read;
        // daemon-forced numeric-ids (-1) still consumes the list from the wire
        // (the sender's own numeric_ids may be 0), so guarding on the bare bool
        // here would misread the list bytes as the next NDX and desync.
        if self.config.flags.numeric_ids.is_explicit() {
            return Ok(());
        }

        let id0_names = self
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::ID0_NAMES));

        let protocol_version = self.protocol.as_u8();

        // upstream: uidlist.c:467 - read the uid list when preserving ownership
        // OR ACLs (`preserve_uid || preserve_acls`). The sender injects named
        // ACL-entry ids into this list so the receiver can remap them.
        if self.config.flags.owner || self.config.flags.acls {
            self.uid_list.read_with_kind(
                reader,
                id0_names,
                protocol_version,
                Some(protocol::idlist::IdKind::Uid),
                // upstream: uidlist.c:272-281 `recv_add_id()` - an unresolved
                // name keeps the sender's numeric id, but only because
                // `user_to_uid()` got an answer. A name converter that could
                // not answer ends the session instead (clientserver.c:1331-1332):
                // mapping a name the operator's converter never approved onto
                // the sender's own id is the failure `name converter` exists
                // to prevent.
                |name| no_id_unless_converter_failed(lookup_user_by_name(name)),
            )?;
        }

        // upstream: uidlist.c:475 - read the gid list under the same condition.
        if self.config.flags.group || self.config.flags.acls {
            self.gid_list.read_with_kind(
                reader,
                id0_names,
                protocol_version,
                Some(protocol::idlist::IdKind::Gid),
                // upstream: uidlist.c:272-281 - as for uids above.
                |name| no_id_unless_converter_failed(lookup_group_by_name(name)),
            )?;
        }

        Ok(())
    }

    /// Registers the user/group names a single file-list entry carried INLINE.
    ///
    /// At protocol >= 30 the sender may describe ownership on the entry itself
    /// (`XMIT_USER_NAME_FOLLOWS` / `XMIT_GROUP_NAME_FOLLOWS`) instead of, or as
    /// well as, in the trailing id list. Upstream resolves those names as it
    /// decodes the entry - `flist.c:1230` calls `recv_user_name()`, which is
    /// the same `recv_add_id()` path `recv_id_list()` uses - so the mapping (and
    /// any `name converter` refusal it triggers) happens even when no trailing
    /// list follows.
    ///
    /// Without this, a peer that only ever sends inline names is never mapped:
    /// `receive_id_lists` reads a list that does not arrive, so nothing reaches
    /// the converter and the entry keeps the sender's raw id.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1223-1245` - `recv_file_entry()` inline name arms
    /// - `uidlist.c:418-457` - `recv_user_name()` / `recv_group_name()`
    #[cfg(unix)]
    pub(crate) fn register_inline_id_names(
        &mut self,
        entry: &protocol::flist::FileEntry,
    ) -> io::Result<()> {
        // upstream: uidlist.c:467,475 - the same `numeric_ids <= 0` gate the
        // trailing list is read under. An explicit client --numeric-ids means
        // the names are not consulted at all.
        if self.config.flags.numeric_ids.is_explicit() {
            return Ok(());
        }

        if (self.config.flags.owner || self.config.flags.acls)
            && let (Some(uid), Some(name)) = (entry.uid(), entry.user_name())
        {
            self.uid_list
                .register_inline_name(uid, name.as_bytes(), |n| {
                    no_id_unless_converter_failed(lookup_user_by_name(n))
                })?;
        }

        if (self.config.flags.group || self.config.flags.acls)
            && let (Some(gid), Some(name)) = (entry.gid(), entry.group_name())
        {
            self.gid_list
                .register_inline_name(gid, name.as_bytes(), |n| {
                    no_id_unless_converter_failed(lookup_group_by_name(n))
                })?;
        }

        Ok(())
    }

    /// Reads UID/GID name-to-ID mapping lists from the sender (non-Unix platforms).
    ///
    /// On non-Unix platforms (e.g., Windows), this reads the ID lists from the wire
    /// but does not resolve user/group names to local IDs since the platform lacks
    /// the POSIX user database. All name lookups return `None`, causing ownership
    /// to fall back to numeric IDs.
    ///
    /// # Platform Behavior
    ///
    /// This matches upstream rsync behavior where platforms without user/group
    /// databases effectively operate as if `--numeric-ids` was specified.
    ///
    /// # Upstream Reference
    ///
    /// - `uidlist.c:462-497` - `recv_id_list()`
    /// - Condition: `(preserve_uid || preserve_acls) && numeric_ids <= 0`
    #[cfg(not(unix))]
    pub(crate) fn receive_id_lists<R: Read + ?Sized>(&mut self, reader: &mut R) -> io::Result<()> {
        // upstream: uidlist.c:467,475 - read for `numeric_ids <= 0`; only an
        // explicit client --numeric-ids (`> 0`) skips the wire read.
        if self.config.flags.numeric_ids.is_explicit() {
            return Ok(());
        }

        let id0_names = self
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::ID0_NAMES));

        let protocol_version = self.protocol.as_u8();

        // upstream: uidlist.c:467,475 - `preserve_uid || preserve_acls` /
        // `preserve_gid || preserve_acls`.
        if self.config.flags.owner || self.config.flags.acls {
            self.uid_list.read_with_kind(
                reader,
                id0_names,
                protocol_version,
                Some(protocol::idlist::IdKind::Uid),
                |_| Ok(None),
            )?;
        }

        if self.config.flags.group || self.config.flags.acls {
            self.gid_list.read_with_kind(
                reader,
                id0_names,
                protocol_version,
                Some(protocol::idlist::IdKind::Gid),
                |_| Ok(None),
            )?;
        }

        Ok(())
    }

    /// Remaps every file-list entry's uid/gid from the sender's raw ids to the
    /// local ids chosen by upstream `match_uid`/`match_gid`.
    ///
    /// Mirrors upstream `recv_id_list()` (uidlist.c:484-496), which rewrites
    /// `F_OWNER`/`F_GROUP` for every flist entry after the name lists are read.
    /// For each entry this applies `recv_add_id`'s precedence (uidlist.c:243-286)
    /// on the RAW sender id and its transmitted name:
    ///
    /// 1. Scan the `--usermap`/`--groupmap` rules FIRST - numeric rules keyed on
    ///    the raw sender id, name/wildcard rules on the transmitted wire name
    ///    (uidlist.c:255-271). The map result wins.
    /// 2. Otherwise fall back to `user_to_uid(name)` - the id-list's
    ///    name-resolved local id (uidlist.c:272-279).
    /// 3. Otherwise keep the raw id (uidlist.c:280-281 / `recv_add_id(.., NULL)`).
    ///
    /// The map is keyed on the raw sender id and the wire name here, before
    /// `F_OWNER` is overwritten: a numeric rule (`--usermap=1000:5000`) keys on
    /// the raw id and a name/wildcard rule (`--usermap=deploy:www-data`) on the
    /// sender name, neither of which survives a premature local-name rewrite.
    ///
    /// Under `--numeric-ids` (explicit or daemon-forced) no name is consulted,
    /// but `--usermap` / `--groupmap` still run on the raw id: upstream remaps
    /// when `!numeric_ids || usermap` (and `groupmap` for groups), and
    /// `recv_add_id()` then sees an empty name, so numeric rules and a `*`
    /// wildcard match while name rules do not. Non-root uid remaps are harmless
    /// because the chown is gated away in `metadata::apply`, matching upstream
    /// where a non-root receiver cannot chown a file to another owner.
    ///
    /// # Upstream Reference
    ///
    /// - `uidlist.c:484-496` - `recv_id_list()` remap loop
    /// - `uidlist.c:243-286` - `recv_add_id()` map-then-name precedence
    pub(crate) fn remap_flist_ownership_from_id_lists(&mut self) {
        self.remap_ownership(0..self.file_list.len());
    }

    /// Maps the ownership of the entries in `range` - the same rules as
    /// [`Self::remap_flist_ownership_from_id_lists`], for one INC_RECURSE
    /// segment as it arrives.
    ///
    /// Under INC_RECURSE no trailing id list is sent, so upstream maps each
    /// entry while decoding it: `recv_file_entry()` calls `recv_user_name()` /
    /// `match_uid()` and `recv_group_name()` / `match_gid()`, which run the
    /// `--usermap` / `--groupmap` rules (flist.c:1223-1245, uidlist.c:243-286).
    /// A mapped entry keeps only the local id, as upstream does; its wire name
    /// is dropped so the metadata apply does not map it a second time.
    pub(crate) fn remap_ownership(&mut self, range: std::ops::Range<usize>) {
        // upstream: uidlist.c:488-495 recv_id_list() - `!numeric_ids || usermap`
        // (`groupmap` for groups); a numeric transfer keeps no names
        // (uidlist.c:427-430), so only the map rules can change an id.
        let numeric = self.config.flags.numeric_ids.maps_numeric();
        if self.config.flags.owner {
            let mapping = self.config.user_mapping.clone();
            let (uid_map, names) = if numeric {
                Default::default()
            } else {
                (self.uid_list.resolved_map(), self.uid_list.names_snapshot())
            };
            let has_rules = mapping.as_ref().is_some_and(|m| !m.is_empty());
            if !uid_map.is_empty() || has_rules {
                for entry in &mut self.file_list[range.clone()] {
                    if let Some(uid) = entry.uid() {
                        let mapped = mapping.as_ref().and_then(|m| {
                            m.map_uid_named(uid, names.get(&uid).map(Vec::as_slice), numeric)
                                .ok()
                                .flatten()
                        });
                        let resolved = mapped.unwrap_or_else(|| *uid_map.get(&uid).unwrap_or(&uid));
                        entry.set_uid(resolved);
                        entry.clear_user_name();
                    }
                }
            }
        }
        if self.config.flags.group {
            let mapping = self.config.group_mapping.clone();
            let (gid_map, names) = if numeric {
                Default::default()
            } else {
                (self.gid_list.resolved_map(), self.gid_list.names_snapshot())
            };
            let has_rules = mapping.as_ref().is_some_and(|m| !m.is_empty());
            if !gid_map.is_empty() || has_rules {
                for entry in &mut self.file_list[range] {
                    if let Some(gid) = entry.gid() {
                        let mapped = mapping.as_ref().and_then(|m| {
                            m.map_gid_named(gid, names.get(&gid).map(Vec::as_slice), numeric)
                                .ok()
                                .flatten()
                        });
                        let resolved = mapped.unwrap_or_else(|| *gid_map.get(&gid).unwrap_or(&gid));
                        entry.set_gid(resolved);
                        entry.clear_group_name();
                    }
                }
            }
        }
    }
}
