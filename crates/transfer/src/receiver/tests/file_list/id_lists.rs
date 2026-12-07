//! `ReceiverContext::receive_id_lists` gating: ensures uid/gid lists are
//! consumed only when the matching server flag is set, that an explicit
//! client `--numeric-ids` short-circuits both lists, and - critically - that
//! a daemon-forced numeric-ids state still reads the list off the wire.
//!
//! upstream: uidlist.c:465,473 - `recv_id_list` runs for `numeric_ids <= 0`
//! (both Off and the daemon-forced `-1`); only an explicit client
//! `--numeric-ids` (`> 0`) skips the read.

use std::io::Cursor;

use super::super::super::ReceiverContext;
use super::super::support::{config_with_flags, test_handshake};
use crate::flags::NumericIds;

#[test]
fn receive_id_lists_skips_when_numeric_ids_explicit() {
    let handshake = test_handshake();
    let config = config_with_flags(true, true, NumericIds::Explicit);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // With an explicit client --numeric-ids (upstream `> 0`), no data is read
    // even with owner/group set: the sender dropped the list from the wire.
    let data: &[u8] = &[];
    let mut cursor = Cursor::new(data);
    let result = ctx.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    // Cursor position unchanged - nothing read
    assert_eq!(cursor.position(), 0);
}

/// Regression pin for the daemon numeric-ids wire desync: a daemon module's
/// `numeric ids = yes` maps to [`NumericIds::DaemonForced`] (upstream `-1`),
/// which suppresses local name resolution but keeps the uid/gid name-list on
/// the wire (`numeric_ids <= 0`). The receiver MUST still consume the list; a
/// prior bool collapse skipped the read and misread the list bytes as the next
/// NDX, hanging every transfer from a real upstream client (whose own
/// `numeric_ids` is `0` and therefore sends a populated list).
///
/// upstream: uidlist.c:465,473 - `(preserve_uid || preserve_acls) && numeric_ids <= 0`.
#[test]
fn receive_id_lists_reads_when_daemon_forced() {
    let handshake = test_handshake();
    let config = config_with_flags(true, true, NumericIds::DaemonForced);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Two empty lists (uid + gid): two varint 0 terminators. Under the old bool
    // behaviour these bytes would be left unread and desync the stream.
    let data: &[u8] = &[0, 0];
    let mut cursor = Cursor::new(data);
    let result = ctx.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    assert_eq!(
        cursor.position(),
        2,
        "daemon-forced numeric-ids must still consume both id lists"
    );
}

#[test]
fn receive_id_lists_reads_uid_list_when_owner_set() {
    let handshake = test_handshake();
    let config = config_with_flags(true, false, NumericIds::Off);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Empty UID list: varint 0 terminator only
    let data: &[u8] = &[0];
    let mut cursor = Cursor::new(data);
    let result = ctx.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    assert_eq!(cursor.position(), 1);
}

#[test]
fn receive_id_lists_reads_gid_list_when_group_set() {
    let handshake = test_handshake();
    let config = config_with_flags(false, true, NumericIds::Off);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Empty GID list: varint 0 terminator only
    let data: &[u8] = &[0];
    let mut cursor = Cursor::new(data);
    let result = ctx.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    assert_eq!(cursor.position(), 1);
}

#[test]
fn receive_id_lists_reads_both_when_owner_and_group_set() {
    let handshake = test_handshake();
    let config = config_with_flags(true, true, NumericIds::Off);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Both lists: two varint 0 terminators
    let data: &[u8] = &[0, 0];
    let mut cursor = Cursor::new(data);
    let result = ctx.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    assert_eq!(cursor.position(), 2);
}

#[test]
fn receive_id_lists_skips_both_when_neither_flag_set() {
    let handshake = test_handshake();
    let config = config_with_flags(false, false, NumericIds::Off);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    let data: &[u8] = &[];
    let mut cursor = Cursor::new(data);
    let result = ctx.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    assert_eq!(cursor.position(), 0);
}

/// Pins the upstream `recv_id_list()` remap: after reading the name list the
/// receiver rewrites every flist entry's uid from the sender's raw id to the
/// LOCAL id resolved from the transmitted name. A sender id that does not exist
/// on the receiver (but whose name does) must end up owned by the local id, not
/// the raw sender id - the whole point of the non-numeric name list.
///
/// upstream: uidlist.c:483-494 `recv_id_list` remap loop via `match_uid`.
#[test]
#[cfg(unix)]
fn remap_rewrites_flist_uid_from_sent_name() {
    use protocol::flist::FileEntry;
    use protocol::idlist::IdList;

    let handshake = test_handshake();
    // owner only (uid list), non-numeric so the name list is read + applied.
    let config = config_with_flags(true, false, NumericIds::Off);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    let proto = ctx.protocol().as_u8();

    // Sender-built uid list: a raw sender uid that does not exist locally,
    // carrying the well-known name "root" (which resolves to 0 everywhere).
    let mut sender = IdList::new();
    sender.add_id(4_000_123, Some(b"root".to_vec()));
    let mut wire = Vec::new();
    sender
        .write(&mut wire, false, proto)
        .expect("write uid list");

    let mut cursor = Cursor::new(wire);
    ctx.receive_id_lists(&mut cursor).expect("read uid list");

    // A file owned by the nonexistent sender uid.
    let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
    entry.set_uid(4_000_123);
    ctx.file_list.push(entry);

    ctx.remap_flist_ownership_from_id_lists();

    assert_eq!(
        ctx.file_list[0].uid(),
        Some(0),
        "receiver must resolve sent name 'root' to local uid 0, not keep the raw sender id"
    );
}

/// `--numeric-ids` (explicit) must leave file ownership as the raw sender id:
/// no name list is read and the remap is a no-op.
#[test]
#[cfg(unix)]
fn remap_keeps_raw_uid_under_numeric_ids() {
    use protocol::flist::FileEntry;

    let handshake = test_handshake();
    let config = config_with_flags(true, false, NumericIds::Explicit);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
    entry.set_uid(4_000_123);
    ctx.file_list.push(entry);

    ctx.remap_flist_ownership_from_id_lists();

    assert_eq!(
        ctx.file_list[0].uid(),
        Some(4_000_123),
        "--numeric-ids must keep the raw sender id"
    );
}

/// Builds a receiver context whose uid list carries `(id, name)` and applies the
/// remap with the supplied `--usermap`, returning the entry's resolved uid.
#[cfg(unix)]
fn remap_uid_with_usermap(sender_uid: u32, sender_name: &[u8], usermap: &str) -> Option<u32> {
    use protocol::flist::FileEntry;
    use protocol::idlist::IdList;

    let handshake = test_handshake();
    let mut config = config_with_flags(true, false, NumericIds::Off);
    config.user_mapping = Some(metadata::UserMapping::parse(usermap).unwrap());
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    let proto = ctx.protocol().as_u8();

    let mut sender = IdList::new();
    sender.add_id(sender_uid, Some(sender_name.to_vec()));
    let mut wire = Vec::new();
    sender
        .write(&mut wire, false, proto)
        .expect("write uid list");

    let mut cursor = Cursor::new(wire);
    ctx.receive_id_lists(&mut cursor).expect("read uid list");

    let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
    entry.set_uid(sender_uid);
    ctx.file_list.push(entry);

    ctx.remap_flist_ownership_from_id_lists();
    ctx.file_list[0].uid()
}

/// Bug #1 (name keying): a NAME `--usermap` rule must match the sender's
/// transmitted name, not a name re-derived from the raw id on the receiver.
///
/// upstream: uidlist.c:257-261 recv_add_id - `strcmp(node->u.name, name)` where
/// `name` is the transmitted wire name. Sender uid 1500 need not exist locally.
#[test]
#[cfg(unix)]
fn remap_usermap_name_rule_matches_sender_name() {
    assert_eq!(
        remap_uid_with_usermap(1500, b"deploy", "deploy:0"),
        Some(0),
        "usermap must map by the sender-transmitted name 'deploy'"
    );
}

/// Bug #1 (wildcard keying): a WILD `--usermap` rule matches the sender name.
///
/// upstream: uidlist.c:256-258 - `wildmatch(node->u.name, name)`.
#[test]
#[cfg(unix)]
fn remap_usermap_wildcard_rule_matches_sender_name() {
    assert_eq!(
        remap_uid_with_usermap(1500, b"deploy", "dep*:0"),
        Some(0),
        "wildcard usermap must map by the sender name 'deploy'"
    );
}

/// Bug #2 (ordering): a NUMERIC `--usermap` rule keys on the RAW sender id and
/// must win over the id-list's local-name resolution. Here the sender name
/// "root" resolves locally to uid 0, so a premature F_OWNER rewrite to 0 (the
/// old behaviour) would make the numeric rule `1500:5000` miss. The map must be
/// applied on the raw id 1500 first.
///
/// upstream: uidlist.c:255-267 + 486 - the uidmap scan runs on the raw id
/// inside match_uid before F_OWNER is rewritten.
#[test]
#[cfg(unix)]
fn remap_usermap_numeric_rule_wins_over_local_name_resolution() {
    assert_eq!(
        remap_uid_with_usermap(1500, b"root", "1500:5000"),
        Some(5000),
        "numeric usermap on the raw id must win over name resolution"
    );
}

/// No `--usermap` rule matches: fall back to the id-list's name-resolved local
/// id (upstream user_to_uid(name)). Sender name "root" resolves to local uid 0.
///
/// upstream: uidlist.c:273-280 recv_add_id fallback.
#[test]
#[cfg(unix)]
fn remap_falls_back_to_local_name_resolution_when_no_rule_matches() {
    assert_eq!(
        remap_uid_with_usermap(1500, b"root", "nomatch:9"),
        Some(0),
        "with no matching rule, ownership follows the local getpwnam(name)"
    );
}

/// A converter that resolves every name to one recognisable id.
///
/// The id is deliberately not the sender's, so "the converter answered" and
/// "the sender's id was kept" cannot be confused.
#[cfg(unix)]
struct ResolvingConverter;

#[cfg(unix)]
impl metadata::id_lookup::NameConverterCallbacks for ResolvingConverter {
    fn uid_to_name(&mut self, _uid: u32) -> metadata::id_lookup::ConverterOutcome<String> {
        metadata::id_lookup::ConverterOutcome::Unknown
    }
    fn gid_to_name(&mut self, _gid: u32) -> metadata::id_lookup::ConverterOutcome<String> {
        metadata::id_lookup::ConverterOutcome::Unknown
    }
    fn name_to_uid(&mut self, _name: &str) -> metadata::id_lookup::ConverterOutcome<u32> {
        metadata::id_lookup::ConverterOutcome::Resolved(4242)
    }
    fn name_to_gid(&mut self, _name: &str) -> metadata::id_lookup::ConverterOutcome<u32> {
        metadata::id_lookup::ConverterOutcome::Resolved(4242)
    }
}

/// THE INLINE-NAME PATH. A peer may describe ownership on the file-list ENTRY
/// (`XMIT_USER_NAME_FOLLOWS`) instead of in the trailing id list, and upstream
/// resolves it right there - `flist.c:1229` calls `recv_user_name()`, the same
/// `recv_add_id()` path `recv_id_list()` uses.
///
/// The wire here is exactly what such a peer sends: one entry carrying the
/// name, then the single end-of-list flag byte and NOTHING else. Deferring
/// every lookup to `receive_id_lists` leaves the name unmapped, because the
/// list it would read never arrives.
///
/// # Upstream Reference
///
/// - `flist.c:1223-1235` - `recv_file_entry()` inline user-name arm
/// - `uidlist.c:418-433` - `recv_user_name()` -> `recv_add_id()`
#[cfg(unix)]
#[test]
fn an_inline_entry_name_is_resolved_without_a_trailing_id_list() {
    let mut entry = protocol::flist::FileEntry::new_file(std::path::PathBuf::from("f"), 0, 0o644);
    entry.set_uid(1000);
    entry.set_user_name("alice".to_string());

    let mut wire = Vec::new();
    let mut writer = protocol::flist::FileListWriter::new(protocol::ProtocolVersion::V32)
        .with_preserve_uid(true)
        .with_name_follows(true);
    writer.write_entry(&mut wire, &entry).expect("write entry");
    // upstream: flist.c:2635 write_end_of_flist() - a single 0 flag byte ends
    // the list in byte-flags mode.
    wire.push(0);
    // An EMPTY trailing id list: the terminator and nothing else. This is what
    // makes the test discriminating rather than merely green - the only place
    // `alice` appears on this wire is the entry itself, so a mapping can only
    // have come from the inline registration.
    protocol::idlist::IdList::new()
        .write(&mut wire, false, 32)
        .expect("write empty id list");

    let handshake = test_handshake();
    let config = config_with_flags(true, false, NumericIds::Off);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    metadata::id_lookup::set_name_converter(Box::new(ResolvingConverter));
    let result = ctx.receive_file_list(&mut Cursor::new(wire.as_slice()));
    metadata::id_lookup::clear_name_converter();

    assert!(result.is_ok(), "the flist must decode: {result:?}");
    assert_eq!(
        ctx.uid_list.match_id(1000),
        4242,
        "the inline name must be resolved through the converter, not left at \
         the sender's id - nothing else on this wire carries it"
    );
}

/// A converter that answers exactly one name and disclaims the rest.
#[cfg(unix)]
struct DisclaimingConverter;

#[cfg(unix)]
impl metadata::id_lookup::NameConverterCallbacks for DisclaimingConverter {
    fn uid_to_name(&mut self, _uid: u32) -> metadata::id_lookup::ConverterOutcome<String> {
        metadata::id_lookup::ConverterOutcome::Unknown
    }
    fn gid_to_name(&mut self, _gid: u32) -> metadata::id_lookup::ConverterOutcome<String> {
        metadata::id_lookup::ConverterOutcome::Unknown
    }
    fn name_to_uid(&mut self, _name: &str) -> metadata::id_lookup::ConverterOutcome<u32> {
        metadata::id_lookup::ConverterOutcome::Unknown
    }
    fn name_to_gid(&mut self, _name: &str) -> metadata::id_lookup::ConverterOutcome<u32> {
        metadata::id_lookup::ConverterOutcome::Unknown
    }
}

/// A converter whose request/answer stream has broken.
#[cfg(unix)]
struct DeadConverter;

#[cfg(unix)]
impl metadata::id_lookup::NameConverterCallbacks for DeadConverter {
    fn uid_to_name(&mut self, _uid: u32) -> metadata::id_lookup::ConverterOutcome<String> {
        metadata::id_lookup::ConverterOutcome::Failed(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ))
    }
    fn gid_to_name(&mut self, _gid: u32) -> metadata::id_lookup::ConverterOutcome<String> {
        metadata::id_lookup::ConverterOutcome::Failed(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ))
    }
    fn name_to_uid(&mut self, _name: &str) -> metadata::id_lookup::ConverterOutcome<u32> {
        metadata::id_lookup::ConverterOutcome::Failed(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ))
    }
    fn name_to_gid(&mut self, _name: &str) -> metadata::id_lookup::ConverterOutcome<u32> {
        metadata::id_lookup::ConverterOutcome::Failed(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ))
    }
}

/// One uid list carrying `1000 -> "alice"`, as the sender writes it.
#[cfg(unix)]
fn uid_list_wire() -> Vec<u8> {
    let mut list = protocol::idlist::IdList::new();
    list.add_id(1000, Some(b"alice".to_vec()));
    let mut wire = Vec::new();
    list.write(&mut wire, false, 32).expect("write id list");
    wire
}

/// A name the converter does not know keeps the sender's numeric id - the
/// tolerated outcome, and the control that makes the next test discriminating.
///
/// upstream: uidlist.c:243-294 `recv_add_id()` - an unresolved name leaves the
/// sender's id in place.
#[cfg(unix)]
#[test]
fn an_unknown_name_keeps_the_senders_id() {
    let handshake = test_handshake();
    let config = config_with_flags(true, false, NumericIds::Off);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    metadata::id_lookup::set_name_converter(Box::new(DisclaimingConverter));
    let wire = uid_list_wire();
    let result = ctx.receive_id_lists(&mut Cursor::new(wire.as_slice()));
    metadata::id_lookup::clear_name_converter();

    assert!(result.is_ok(), "an unknown name is not a transfer error");
    assert_eq!(
        ctx.uid_list.match_id(1000),
        1000,
        "the sender's id is kept when the converter does not know the name"
    );
}

/// THE FAIL-CLOSED CASE. A name converter that could not answer must not be
/// read as "this name has no local id": that verdict silently installs the
/// SENDER's numeric id for every named owner in the transfer, which is the
/// ownership decision the operator configured a converter to take away from
/// the sender.
///
/// upstream: clientserver.c:1338-1343 - a converter that cannot be spoken to
/// is `exit_cleanup(RERR_SOCKETIO)`; the session never proceeds to map names
/// without it.
#[cfg(unix)]
#[test]
fn a_dead_converter_aborts_instead_of_keeping_the_senders_id() {
    let handshake = test_handshake();
    let config = config_with_flags(true, false, NumericIds::Off);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    metadata::id_lookup::set_name_converter(Box::new(DeadConverter));
    let wire = uid_list_wire();
    let result = ctx.receive_id_lists(&mut Cursor::new(wire.as_slice()));
    metadata::id_lookup::clear_name_converter();

    let err = result.expect_err("a dead converter must end the transfer");
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe, "{err}");
}

/// Under INC_RECURSE there is no trailing id list (`flist.c:3296-3299` reads it
/// only `!inc_recurse`), so upstream maps each entry's group as it is decoded:
/// `recv_file_entry()` calls `match_gid()`/`recv_group_name()`, which run the
/// `--groupmap` rules (`flist.c:1235-1244`, `uidlist.c:243-294`). A push into
/// an oc daemon negotiates INC_RECURSE, so a receiver that only remapped after
/// the trailing list kept the sender's gid in every segment.
#[cfg(unix)]
#[test]
fn groupmap_applies_to_every_inc_recurse_segment() {
    use protocol::CompatibilityFlags;
    use protocol::codec::{NDX_FLIST_EOF, NDX_FLIST_OFFSET, NdxCodec, create_ndx_codec};
    use protocol::flist::{FileEntry, FileListWriter};
    use std::path::PathBuf;

    let entry = |mut e: FileEntry| {
        e.set_gid(1000);
        e.set_mtime(1_700_000_000, 0);
        e
    };
    let mut handshake = test_handshake();
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut config = config_with_flags(false, true, NumericIds::Off);
    config.group_mapping = Some(metadata::GroupMapping::parse("*:998").unwrap());
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    let protocol = ctx.protocol();

    let mut w = FileListWriter::new(protocol).with_preserve_gid(true);
    let mut initial = Vec::new();
    for e in [
        FileEntry::new_directory(PathBuf::from("."), 0o755),
        FileEntry::new_directory(PathBuf::from("d"), 0o755),
        FileEntry::new_file(PathBuf::from("f"), 1, 0o644),
    ] {
        w.write_entry(&mut initial, &entry(e)).unwrap();
    }
    w.write_end(&mut initial, None).unwrap();
    ctx.receive_file_list(&mut Cursor::new(initial)).unwrap();

    let mut codec = create_ndx_codec(protocol.as_u8());
    let mut subs = Vec::new();
    codec.write_ndx(&mut subs, NDX_FLIST_OFFSET - 1).unwrap();
    w.write_entry(
        &mut subs,
        &entry(FileEntry::new_file(PathBuf::from("d/g"), 1, 0o644)),
    )
    .unwrap();
    w.write_end(&mut subs, None).unwrap();
    codec.write_ndx(&mut subs, NDX_FLIST_EOF).unwrap();
    ctx.receive_extra_file_lists(&mut Cursor::new(subs))
        .unwrap();

    let gids: Vec<_> = ctx
        .file_list()
        .iter()
        .map(|e| (e.path().clone(), e.gid()))
        .collect();
    assert_eq!(gids.len(), 4, "both segments must be decoded: {gids:?}");
    for (path, gid) in gids {
        assert_eq!(gid, Some(998), "--groupmap='*:998' must map {path:?}");
    }
}

/// The same mapping when the sender names the group on the entry
/// (`XMIT_GROUP_NAME_FOLLOWS`), as an oc or upstream sender does at
/// protocol >= 30: `recv_group_name()` runs the rules once, on the wire name
/// (flist.c:1239-1240, uidlist.c:438-457), and the entry keeps only the
/// mapped id. A name left on the entry would be mapped a second time when the
/// metadata is applied, so `1000:2000,2000:3000` would end at 3000.
#[cfg(unix)]
#[test]
fn inc_recurse_inline_named_entry_is_mapped_once() {
    use protocol::CompatibilityFlags;
    use protocol::flist::{FileEntry, FileListWriter};
    use std::path::PathBuf;

    let mut handshake = test_handshake();
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut config = config_with_flags(false, true, NumericIds::Off);
    config.group_mapping = Some(metadata::GroupMapping::parse("1000:2000,2000:3000").unwrap());
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    let mut w = FileListWriter::new(ctx.protocol())
        .with_preserve_gid(true)
        .with_name_follows(true);
    let mut wire = Vec::new();
    let mut e = FileEntry::new_file(PathBuf::from("f"), 1, 0o644);
    e.set_gid(1000);
    e.set_group_name("somegroup".to_string());
    e.set_mtime(1_700_000_000, 0);
    w.write_entry(&mut wire, &e).unwrap();
    w.write_end(&mut wire, None).unwrap();
    ctx.receive_file_list(&mut Cursor::new(wire)).unwrap();

    let entry = &ctx.file_list()[0];
    assert_eq!(entry.gid(), Some(2000));
    assert_eq!(
        entry.group_name(),
        None,
        "a mapped entry must not carry the wire name into the metadata apply"
    );
}

/// Applies the remap to one entry owned by `sender_uid:sender_gid` under the
/// given numeric-ids mode and maps, with a uid/gid list naming both ids
/// `root` when the mode still reads the lists.
#[cfg(unix)]
fn remap_numeric(
    mode: NumericIds,
    usermap: Option<&str>,
    groupmap: Option<&str>,
) -> (Option<u32>, Option<u32>) {
    use protocol::flist::FileEntry;
    use protocol::idlist::IdList;

    let handshake = test_handshake();
    let mut config = config_with_flags(true, true, mode);
    config.user_mapping = usermap.map(|m| metadata::UserMapping::parse(m).unwrap());
    config.group_mapping = groupmap.map(|m| metadata::GroupMapping::parse(m).unwrap());
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    let proto = ctx.protocol().as_u8();

    if !mode.is_explicit() {
        let mut wire = Vec::new();
        for id in [1500, 2500] {
            let mut list = IdList::new();
            list.add_id(id, Some(b"root".to_vec()));
            list.write(&mut wire, false, proto).expect("write id list");
        }
        ctx.receive_id_lists(&mut Cursor::new(wire))
            .expect("read id lists");
    }

    let mut entry = FileEntry::new_file("f".into(), 0, 0o644);
    entry.set_uid(1500);
    entry.set_gid(2500);
    ctx.file_list.push(entry);
    ctx.remap_flist_ownership_from_id_lists();
    (ctx.file_list[0].uid(), ctx.file_list[0].gid())
}

/// `--numeric-ids` skips the name lookup, not `--usermap` / `--groupmap`:
/// rsync 3.5.2 remaps when `!numeric_ids || usermap` (`groupmap` for groups)
/// and `recv_add_id()` sees an empty name, so a numeric rule and a `*`
/// wildcard apply while a name rule cannot match. Before the fix the remap
/// returned early and the entry kept the sender's ids.
///
/// upstream: uidlist.c:488-495 recv_id_list(), uidlist.c:243-286 recv_add_id().
#[test]
#[cfg(unix)]
fn remap_numeric_ids_still_applies_usermap_and_groupmap() {
    for mode in [NumericIds::Explicit, NumericIds::DaemonForced] {
        assert_eq!(
            remap_numeric(mode, Some("1500:7000"), Some("2500:8000")),
            (Some(7000), Some(8000)),
            "{mode:?}: numeric rules key on the raw sender id"
        );
        assert_eq!(
            remap_numeric(mode, Some("*:7001"), Some("*:8001")),
            (Some(7001), Some(8001)),
            "{mode:?}: `*` matches the empty name"
        );
        assert_eq!(
            remap_numeric(mode, Some("root:7002"), Some("root:8002")),
            (Some(1500), Some(2500)),
            "{mode:?}: a name rule cannot match, and the sent names are not resolved"
        );
        assert_eq!(
            remap_numeric(mode, None, None),
            (Some(1500), Some(2500)),
            "{mode:?}: no map keeps the raw ids"
        );
    }
}
