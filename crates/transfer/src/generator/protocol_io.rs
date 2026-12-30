//! Protocol I/O operations for the generator role.
//!
//! Handles file list transmission (`send_file_list`, `encode_and_send_segment`),
//! UID/GID name mapping lists (`send_id_lists`), signature block reading from
//! the receiver, and NDX + iflags wire encoding.
//!
//! # Upstream Reference
//!
//! - `flist.c:2827-3212` - File list building and sending
//! - `uidlist.c:442-449` - `send_id_lists()` for name-based ownership
//! - `sender.c:403` - `receive_sums()` reads signature blocks

use std::io::{self, IoSlice, Read, Write};
use std::ops::Range;
use std::time::{Duration, Instant};

use logging::{InfoFlag, PhaseTimer, info_gte};
use protocol::CompatibilityFlags;
use protocol::ProtocolVersion;
use protocol::codec::{NDX_FLIST_EOF, NDX_FLIST_OFFSET, NdxCodec, NdxCodecEnum};
use protocol::flist::{FLIST_START_LARGE, FlistGrowth, ProcessRole};

use checksums::RollingDigest;
use signature::{DigestBuf, SignatureBlock};

use super::GeneratorContext;
use super::item_flags::ItemFlags;
use crate::writer::MsgInfoSender;

/// Per-file NDX + item-flags header that precedes a file's `sum_head` / delta
/// payload on the wire.
///
/// Bundles the NDX with the iflags-gated trailing fields that always travel
/// together (upstream `sender.c:483-500`): `fnamecmp_type` is emitted when
/// `iflags.has_basis_type()` and `xname` when `iflags.has_xname()`. Grouping
/// them as a single parameter object keeps the two writer methods below at a
/// manageable arity and prevents the four fields from drifting apart at call
/// sites.
/// Log class of a sender-side diagnostic, mirroring upstream's `enum logcode`.
///
/// The class selects the multiplexed message code a server frames the text
/// with; [`GeneratorContext::emit_sender_diagnostic`] owns that mapping.
///
/// # Upstream Reference
///
/// - `log.c:605-624` - `rwrite()` maps `FWARNING` / `FERROR_XFER` to stderr
/// - `log.c:626-636` - `am_server` re-sends the same code as a `MSG_*` frame
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SenderDiagnostic {
    /// Upstream `FWARNING`. Downgrades to `MSG_INFO` below protocol 30, which
    /// has no `MSG_WARNING` (`log.c:628-633`).
    Warning,
    /// Upstream `FERROR_XFER`. `MSG_ERROR_XFER` exists at every supported
    /// protocol, so it never downgrades.
    ErrorXfer,
    /// Upstream `FINFO`. Rides `MSG_INFO` at every supported protocol and
    /// lands on the peer's STDOUT, not its stderr (`log.c:618-626`).
    Info,
}

pub(super) struct NdxAttrs<'a> {
    /// Wire NDX of the file (diff-encoded by the NDX codec).
    pub ndx: i32,
    /// 16-bit item flags; the `*_FOLLOWS` bits gate the two fields below.
    pub iflags: &'a ItemFlags,
    /// fnamecmp basis type, written only when `iflags.has_basis_type()`.
    pub fnamecmp_type: Option<protocol::FnameCmpType>,
    /// Extended name, written as a vstring only when `iflags.has_xname()`.
    pub xname: Option<&'a [u8]>,
}
use crate::receiver::SumHead;

impl GeneratorContext {
    /// Sends UID/GID name-to-ID mapping lists to the receiver.
    ///
    /// When `--numeric-ids` is not set, transmits name mappings so the receiver can
    /// translate user/group names to local numeric IDs. When `--numeric-ids` is set,
    /// no mappings are sent and numeric IDs are used as-is.
    ///
    /// # Wire Format
    ///
    /// Each list contains `(varint id, byte name_len, name_bytes)*` tuples terminated
    /// by `varint 0`. With `ID0_NAMES` compat flag, an additional name for id=0
    /// follows the terminator.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2876-2877` - `if (numeric_ids <= 0 && !inc_recurse) send_id_lists(f);`
    /// - `uidlist.c:442-449` - `send_id_lists()`
    pub(crate) fn send_id_lists<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::INC_RECURSE));

        // upstream: flist.c:3166 - `if (numeric_ids <= 0 && !inc_recurse)
        // send_id_lists(f);`. The list stays on the wire for `numeric_ids <= 0`
        // (Off and daemon-forced -1); only an explicit client --numeric-ids
        // (`> 0`) drops it. Under daemon-forced numeric-ids the list is sent but
        // empty, since add_uid()/add_gid() are gated on `!numeric_ids`.
        if inc_recurse || self.config.flags.numeric_ids.is_explicit() {
            return Ok(());
        }

        let id0_names = self
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::ID0_NAMES));
        let protocol_version = self.protocol.as_u8();

        // upstream: uidlist.c:444,447 - send the uid/gid list when preserving
        // ownership OR ACLs. `--acls` injects named-entry ids into the same
        // list (see collect_acl_id_mappings), so the receiver can remap them.
        if self.config.flags.owner || self.config.flags.acls {
            self.uid_list.write(writer, id0_names, protocol_version)?;
        }
        if self.config.flags.group || self.config.flags.acls {
            self.gid_list.write(writer, id0_names, protocol_version)?;
        }
        // No flush: upstream send_id_lists() runs inside send_file_list(),
        // which leaves the whole list for the caller's one flush (main.c:1520).
        Ok(())
    }

    /// Feeds named ACL-entry user/group ids into the shared uid/gid id-list.
    ///
    /// Mirrors upstream `send_ida_entries()` (`acls.c:822-828`), which calls
    /// `add_uid(ida->id)`/`add_gid(ida->id)` for every named ACL entry (unless
    /// `numeric_ids`) so the receiver remaps those ids through the same table as
    /// file owners via `match_acl_ids()` (`uidlist.c:518-519`).
    ///
    /// Must run after the file list is sent (so the ACL cache is fully
    /// populated) and before [`Self::send_id_lists`]. No-op under `numeric_ids`,
    /// when `--acls` is disabled, or when the sender-side ACL cache is
    /// unavailable.
    #[cfg(unix)]
    pub(crate) fn collect_acl_id_mappings(&mut self) -> io::Result<()> {
        use metadata::id_lookup::{
            lookup_group_name_cached, lookup_user_name_cached, no_id_unless_converter_failed,
        };

        // upstream: acls.c:825,827 - `name = numeric_ids ? NULL : add_uid(...)`;
        // the named-entry id is added (and later mapped) only when names are in
        // play, i.e. `numeric_ids == 0`. Both daemon-forced and explicit
        // numeric-ids suppress it (`numeric_ids != 0`).
        if self.config.flags.numeric_ids.maps_numeric() || !self.config.flags.acls {
            return Ok(());
        }

        let Some(writer) = self.incremental.flist_writer_cache.as_ref() else {
            return Ok(());
        };

        // Snapshot the (id, is_user) pairs so the borrow of the cache ends
        // before we mutate the id-lists.
        let named: Vec<(u32, bool)> = writer
            .acl_cache()
            .iter_acls()
            .flat_map(|acl| acl.names.iter())
            .map(|ida| (ida.id, ida.is_user()))
            .collect();

        for (id, is_user) in named {
            if is_user {
                if !self.uid_list.contains(id) {
                    // As in `collect_id_mappings`: a converter that could not
                    // answer ends the session rather than producing a nameless
                    // entry the receiver would map by raw id.
                    let name = no_id_unless_converter_failed(lookup_user_name_cached(id))?;
                    self.uid_list.add_id(id, name);
                }
            } else if !self.gid_list.contains(id) {
                let name = no_id_unless_converter_failed(lookup_group_name_cached(id))?;
                self.gid_list.add_id(id, name);
            }
        }

        Ok(())
    }

    /// No-op on non-Unix platforms - ACL ids are not remapped by numeric id.
    #[cfg(not(unix))]
    pub(crate) fn collect_acl_id_mappings(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Sends io_error flag for protocol < 30.
    ///
    /// For protocol >= 30, errors are sent as part of the file list end marker
    /// via SAFE_FILE_LIST support instead.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3170-3171`: `write_int(f, ignore_errors ? 0 : io_error);`
    pub(super) fn send_io_error_flag<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        if self.protocol.uses_fixed_encoding() {
            // upstream: flist.c:2845-2846
            let value = if self.config.deletion.ignore_errors {
                0
            } else {
                self.io_error
            };
            // No flush: this word still belongs to send_file_list()'s
            // buffered output, flushed once by main.c:1520.
            writer.write_all(&value.to_le_bytes())?;
        }
        Ok(())
    }

    /// Reads the generator's xattr abbreviation request when `ITEM_REPORT_XATTR`
    /// is set in iflags and xattrs are preserved.
    ///
    /// The generator emits a varint stream of delta-encoded 1-based entry
    /// numbers terminated by `0`, even when no entries are flagged for
    /// transfer. Consuming this stream is mandatory whenever the gating
    /// condition holds, otherwise the subsequent `sum_head` read picks up the
    /// terminator byte and the wire stream desynchronises - the failure
    /// observed under `-X --fake-super` where small-value xattr counts differ
    /// between the sender and receiver sides.
    ///
    /// Returns the per-file `XattrList` with `XSTATE_TODO` entries marked for
    /// the indices the generator requested, ready to be passed to
    /// [`Self::send_xattr_response`]. Returns `None` when no
    /// xattr request is expected on the wire.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:634-637` - `recv_xattr_request()` called when
    ///   `preserve_xattrs && iflags & ITEM_REPORT_XATTR && do_xfers
    ///    && !(want_xattr_optim && BITS_SET(iflags, ITEM_XNAME_FOLLOWS|ITEM_LOCAL_CHANGE))`
    /// - `xattrs.c:712-801` - `recv_xattr_request()` sender path marks entries
    ///   `XSTATE_TODO` for items the generator wants the full value of.
    pub(super) fn read_generator_xattr_request_if_any<R: Read>(
        &self,
        reader: &mut R,
        ndx: usize,
        iflags: &ItemFlags,
        lists: &mut protocol::flist::FileListWriter,
    ) -> io::Result<Option<XattrRequest>> {
        // upstream: sender.c:635 - `preserve_xattrs && ... && do_xfers`
        if !self.config.flags.xattrs || !self.config.flags.do_xfers() {
            return Ok(None);
        }
        if iflags.raw() & ItemFlags::ITEM_REPORT_XATTR == 0 {
            return Ok(None);
        }
        // upstream: sender.c:636 also gates on the want_xattr_optim hardlink
        // optimisation. upstream: compat.c:783 -
        // `want_xattr_optim = protocol_version >= 31 && !(compat_flags & CF_AVOID_XATTR_OPTIM)`.
        // The optimisation only exists at protocol 31+, so it must stay off for
        // proto-30 peers (rsync 3.0.x) where CF_AVOID_XATTR_OPTIM is undefined -
        // otherwise the generator skips a request the sender still expects and
        // desyncs the stream.
        let want_xattr_optim = self.protocol.as_u8() >= 31
            && self
                .compat_flags
                .is_none_or(|f| !f.contains(CompatibilityFlags::AVOID_XATTR_OPTIMIZATION));
        if want_xattr_optim
            && (iflags.raw() & ItemFlags::ITEM_XNAME_FOLLOWS != 0)
            && (iflags.raw() & super::item_flags::ItemFlags::ITEM_LOCAL_CHANGE != 0)
        {
            return Ok(None);
        }

        // upstream: xattrs.c:718-719 - the request is applied to the one list
        // the file-list entry indexes, shared by every file with equal xattrs,
        // so an item asked for once stays answered for all of them.
        // upstream: xattrs.c:767 names the file by f_name(file, NULL), its
        // file-list name.
        // upstream: xattrs.c:720-724 - the list is reached through the index
        // the entry kept when it was sent (`F_XATTR(file)`), not searched for.
        let entry = self.file_list.get(ndx);
        let fname = entry.map_or_else(String::new, |entry| entry.path().display().to_string());
        let list = entry.and_then(protocol::flist::FileEntry::xattr_ndx);
        let mut none = protocol::xattr::XattrList::new();
        let target = match list.and_then(|index| lists.sent_xattr_list_mut(index)) {
            Some(target) => target,
            None => &mut none,
        };
        protocol::xattr::recv_xattr_request(reader, target, &fname)?;
        // A value asked for with an earlier entry that was declined is still
        // marked, and is sent with this one.
        #[cfg(all(unix, feature = "xattr"))]
        let asks_for_values = target
            .entries()
            .iter()
            .any(|item| item.state() == protocol::xattr::XattrState::Todo);
        Ok(Some(XattrRequest {
            list,
            #[cfg(all(unix, feature = "xattr"))]
            asks_for_values,
            #[cfg(all(unix, feature = "xattr"))]
            parent: None,
        }))
    }

    /// Writes NDX, iflags and the fields their `*_FOLLOWS` bits announce:
    /// the part of upstream's `write_ndx_and_attrs()` before its xattr
    /// response, which [`Self::send_xattr_response`] writes.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:483-494` - `write_ndx_and_attrs()` up to the
    ///   `send_xattr_request()` call
    pub(super) fn write_ndx_and_iflags<W: Write>(
        &self,
        writer: &mut W,
        ndx_codec: &mut impl NdxCodec,
        attrs: &NdxAttrs<'_>,
    ) -> io::Result<()> {
        let NdxAttrs {
            ndx,
            iflags,
            fnamecmp_type,
            xname,
        } = *attrs;
        ndx_codec.write_ndx(writer, ndx)?;
        if self.protocol.supports_iflags() {
            // upstream: sender.c:483-500 - write_shortint(f_out, iflags) writes the
            // FULL 16-bit iflags, including the ITEM_BASIS_TYPE_FOLLOWS /
            // ITEM_XNAME_FOLLOWS framing bits. The receiver reads those bits to
            // decide whether the trailing fnamecmp_type / xname fields follow;
            // `significant_wire_bits` strips them (it exists for itemize display
            // only), so the receiver stops expecting the trailing bytes and the
            // wire desyncs - over a socket the goodbye then closes with unread
            // data and the kernel RSTs the stream.
            writer.write_all(&((iflags.raw() & 0xFFFF) as u16).to_le_bytes())?;
        }
        // upstream: sender.c:492-494 - write fnamecmp_type and the extended name
        // immediately after iflags when their *_FOLLOWS bits are set.
        if iflags.has_basis_type()
            && let Some(ft) = fnamecmp_type
        {
            writer.write_all(&[ft.to_wire()])?;
        }
        if iflags.has_xname() {
            // upstream: sender.c:495 write_vstring(f_out, xname, strlen(xname)).
            // The xname length prefix is a 1- or 2-byte vstring (io.c:2655), NOT
            // a varint: the two encodings only agree for len <= 0x7F, so a longer
            // fuzzy basename or hard-link leader name would desync the receiver's
            // read_vstring (io.c:2347). An empty xname still emits its 0 length
            // byte.
            protocol::write_vstring(writer, xname.unwrap_or(&[]))?;
        }
        Ok(())
    }

    /// Answers a generator request read by
    /// [`Self::read_generator_xattr_request_if_any`]: for each item of the
    /// shared list still marked requested, marks it answered and writes its
    /// relative `num`, the value's current length and the value.
    ///
    /// Every entry type is re-read - file, directory, symlink, device or
    /// special - under its local name and without being opened for reading:
    /// like upstream's `lgetxattr(2)`, the read needs no read permission and
    /// never follows a final symlink, under `-L` too. The read is by path, so
    /// a directory of the entry's name that became a symlink is followed, as
    /// in upstream; the operand's own directory is the one entered earlier
    /// (see [`Self::reread_entry_xattr`]).
    ///
    /// A failed read prints upstream's lines after the item's `num`, sets
    /// `got_xfer_error` (exit 23) and answers the item with a zero length.
    ///
    /// # Upstream Reference
    ///
    /// - `xattrs.c:654-706` - `send_xattr_request()` sender path:
    ///   `XSTATE_TODO` -> `XSTATE_DONE`, `write_varint(num - prior_req)`,
    ///   then `failed to re-read xattr %s for %s` and a zero length on
    ///   failure, and `write_byte(f_out, 0)` after the list
    /// - `xattrs.c:200-244` - `get_xattr_data()` with fd -1 reads by path
    ///   (`sys_lgetxattr`) in two calls, each with its own message
    /// - `sender.c:483-500` - called from `write_ndx_and_attrs()`: at
    ///   `sender.c:645` for an item that is not transferred, with nothing
    ///   open, and at `sender.c:865` after the transfer's open
    pub(super) fn send_xattr_response<W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
        lists: &mut protocol::flist::FileListWriter,
        request: Option<XattrRequest>,
        ndx: usize,
    ) -> io::Result<()> {
        let Some(request) = request else {
            return Ok(());
        };
        match request
            .list
            .and_then(|index| lists.sent_xattr_list_mut(index))
        {
            Some(list) => {
                protocol::xattr::send_sender_xattr_response(writer, list, |writer, item| {
                    self.reread_xattr_value(writer, ndx, &request, item)
                })
            }
            None => protocol::write_varint(writer, 0),
        }
    }

    /// Re-reads one requested value, printing upstream's lines on failure.
    #[cfg(all(unix, feature = "xattr"))]
    fn reread_xattr_value<'a, W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
        ndx: usize,
        request: &XattrRequest,
        item: &'a protocol::xattr::XattrEntry,
    ) -> io::Result<Option<std::borrow::Cow<'a, [u8]>>> {
        let source_path = self.reconstruct_source_path(ndx);
        let local = item.local_name();
        let read = self.reread_entry_xattr(ndx, request, &source_path, local, item.datum_len());
        if let metadata::StagedRead::Value(value) = read {
            return Ok(Some(value.into()));
        }
        let full = crate::full_fname::full_fname(
            &source_path.display().to_string(),
            self.full_fname_paths(),
        );
        if let Some(line) =
            engine::local_copy::xattr_reread::reread_failure_line(&read, &full, local)
        {
            self.emit_sender_diagnostic(writer, SenderDiagnostic::ErrorXfer, line)?;
        }
        // upstream: xattrs.c:695 names the file by its file-list name.
        let fname = self
            .file_list
            .get(ndx)
            .map_or_else(String::new, |entry| entry.path().display().to_string());
        self.emit_sender_diagnostic(
            writer,
            SenderDiagnostic::ErrorXfer,
            engine::local_copy::xattr_reread::reread_failed_line(local, &fname),
        )?;
        Ok(None)
    }

    /// Reads one value of entry `ndx`, without following a final symlink:
    /// upstream's `lgetxattr(fname)`, where `fname` is relative to the operand
    /// directory the sender is in.
    ///
    /// On Linux the name is resolved beneath the held operand directory (see
    /// [`Self::enter_entry_operand`]), so replacing that directory after it
    /// was entered does not redirect the read. Symlinks below it are followed,
    /// as in upstream, except under `--confine-root`: the value is then read
    /// in the directory [`Self::confine_xattr_request`] has found.
    ///
    /// Without `/proc` (a chroot that lacks it), and on other Unixes, no path
    /// names an entry beneath a descriptor, and `path` is resolved anew for
    /// each read: a replaced operand directory is followed, except that a
    /// daemon no chroot guards first checks that it is still inside the
    /// module, and a sender under `--confine-root` that the entry is still
    /// inside the root. A refusal is then the read's error.
    ///
    /// # Upstream Reference
    ///
    /// - `xattrs.c:200-203` - `get_xattr_data()` with fd -1
    #[cfg(all(unix, feature = "xattr"))]
    fn reread_entry_xattr(
        &self,
        ndx: usize,
        request: &XattrRequest,
        path: &std::path::Path,
        local_name: &[u8],
        expected_len: usize,
    ) -> metadata::StagedRead {
        if let Some((dir, leaf)) = &request.parent {
            use std::os::fd::AsFd;
            let held = fast_io::descriptor_path(dir.as_fd(), leaf.as_ref());
            return metadata::reread_xattr(
                held.as_deref().unwrap_or(path),
                local_name,
                expected_len,
            );
        }
        if let Some(held) = self.path_in_operand_dir(ndx) {
            return metadata::reread_xattr(&held, local_name, expected_len);
        }
        if self.guards_operand_dirs()
            && let Err(error) = self
                .source_open()
                .check_operand_dir(&self.source_bases[ndx])
        {
            return metadata::StagedRead::Query(error);
        }
        metadata::reread_xattr(path, local_name, expected_len)
    }

    /// Without Unix xattr support the values come from a backend with no
    /// entry read, so a request is answered with the file-list value.
    #[cfg(not(all(unix, feature = "xattr")))]
    #[allow(clippy::unnecessary_wraps)]
    fn reread_xattr_value<'a, W: Write>(
        &mut self,
        _writer: &mut super::super::writer::ServerWriter<W>,
        _ndx: usize,
        _request: &XattrRequest,
        item: &'a protocol::xattr::XattrEntry,
    ) -> io::Result<Option<std::borrow::Cow<'a, [u8]>>> {
        Ok(Some(item.datum().into()))
    }

    /// Emits a sender-side diagnostic, framing it for the peer when this
    /// process is the server.
    ///
    /// Upstream `rwrite()` sends the multiplexed frame *instead of* writing the
    /// text to the server's own stderr (`send_msg(...); return;`), so a client
    /// behind a daemon or SSH connection renders the line exactly once. Doing
    /// both would duplicate it over SSH, where the server's stderr is already
    /// forwarded. `text` carries its trailing newline, as upstream's payload
    /// does. A name in it goes out raw: whoever prints the line escapes it.
    ///
    /// This is the single place the server-vs-client and the protocol-30
    /// downgrade rules are applied; every sender diagnostic - per-file
    /// (`sender.c`) and file-list walk (`flist.c`) alike - routes through here.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c` `rwrite()` - a daemon hands every message to `logit()` first,
    ///   also one that `--quiet` drops
    /// - `log.c:626-642` - `am_server` sends the frame and returns
    /// - `log.c:628-633` - `MSG_WARNING` -> `MSG_INFO` downgrade below protocol 30
    /// - `log.c:606-607` - `case FERROR_XFER: got_xfer_error = 1;`, set before
    ///   the frame is handed to the peer and regardless of server-vs-client, so
    ///   a sender that only *reports* the error still exits `RERR_PARTIAL`
    pub(super) fn emit_sender_diagnostic<W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
        kind: SenderDiagnostic,
        text: impl AsRef<[u8]>,
    ) -> io::Result<()> {
        let text = text.as_ref();
        let line = text.strip_suffix(b"\n").unwrap_or(text);
        if let Some(log) = &self.daemon_log_sink {
            log.write(line);
        }
        if kind == SenderDiagnostic::ErrorXfer {
            self.got_xfer_error = true;
        }
        // upstream: log.c:613-615 - `case FINFO: if (quiet) return;` sits in
        // rwrite's switch, which runs BEFORE the `am_server` send_msg() at
        // log.c:626. A quiet server therefore never frames the message at all,
        // rather than framing it and leaving the client to drop it.
        if kind == SenderDiagnostic::Info && logging::finfo_suppressed() {
            return Ok(());
        }
        if self.config.connection.client_mode || !writer.is_multiplexed() {
            // upstream: log.c:618-626 - `rwrite()` sends FINFO to the "out"
            // stream (stdout) and FWARNING/FERROR_XFER to stderr, and `--quiet`
            // is applied on the FINFO arm only. Routing Info through the
            // logging facility keeps both of those.
            match kind {
                SenderDiagnostic::Info => logging::emit_line(logging::LogCode::Info, line),
                _ => logging::escape::eprint_terminal_line_bytes(line),
            }
            return Ok(());
        }
        match kind {
            SenderDiagnostic::Warning => writer.send_msg_warning(text),
            SenderDiagnostic::ErrorXfer => writer.send_msg_error_xfer(text),
            SenderDiagnostic::Info => writer.send_msg_info(text),
        }
    }

    /// Delivers the diagnostics that the file-list walk queued while no writer
    /// was in scope.
    ///
    /// Upstream reports these inline from `send_file_list()` because `rwrite()`
    /// reaches `f_out` directly. oc builds the whole list in memory before
    /// `send_file_list()` writes a byte, so draining the queue here - after the
    /// walk, before the list - puts the frames on the wire in the same order a
    /// peer would have seen them.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2313`, `flist.c:3038` - `link_stat %s failed` (FERROR_XFER)
    /// - `flist.c:2462` - `opendir %s failed` (FERROR_XFER)
    /// - `flist.c:2519` - `readdir(%s)` (FERROR_XFER)
    /// - `flist.c:1751` - `file has vanished: %s` (FWARNING)
    pub(super) fn flush_flist_diagnostics<W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
    ) -> io::Result<()> {
        for (kind, text) in std::mem::take(&mut self.pending_flist_diagnostics) {
            self.emit_sender_diagnostic(writer, kind, text)?;
        }
        Ok(())
    }

    /// Tells the receiver that file `ndx` will not be sent.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:815-816` - `if (protocol_version >= 30) send_msg_int(MSG_NO_SEND, ndx);`
    pub(super) fn decline_file<W: Write>(
        &self,
        writer: &mut super::super::writer::ServerWriter<W>,
        ndx: i32,
    ) -> io::Result<()> {
        if self.protocol.supports_generator_messages() {
            writer.send_no_send(ndx)?;
        }
        Ok(())
    }

    /// Records an I/O error, logs the appropriate warning/error, and sends
    /// MSG_NO_SEND for protocol >= 30.
    ///
    /// For `NotFound` errors, logs "file has vanished: <path>" (upstream: `FWARNING`)
    /// and sets `IOERR_VANISHED`. For other errors, logs the open failure as an error
    /// and sets `IOERR_GENERAL`.
    ///
    /// The `path_display` parameter is a pre-formatted path string reconstructed
    /// from the entry's interned source base (see
    /// [`GeneratorContext::reconstruct_source_path`](super::GeneratorContext::reconstruct_source_path)).
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:803-818`: open failure handling with vanished vs general distinction
    pub(super) fn record_open_failure<W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
        ndx: i32,
        error: &io::Error,
        path_display: &str,
    ) -> io::Result<()> {
        let fname = crate::full_fname::full_fname(path_display, self.full_fname_paths());
        if error.kind() == io::ErrorKind::NotFound {
            self.io_error |= super::io_error_flags::IOERR_VANISHED;
            // upstream: sender.c:806-809 - rprintf(c, "file has vanished: %s\n", full_fname(...)).
            // `c` is FERROR only for a protocol < 28 daemon; oc's protocol floor
            // is 28, so this is always FWARNING. `fname` is already quoted and
            // carries the daemon module suffix (util1.c:1650 full_fname).
            self.emit_sender_diagnostic(
                writer,
                SenderDiagnostic::Warning,
                format!("file has vanished: {fname}\n"),
            )?;
        } else {
            self.io_error |= super::io_error_flags::IOERR_GENERAL;
            // upstream: sender.c:811 - rsyserr(FERROR_XFER, errno, "send_files failed to open %s", ...)
            let text = format!(
                "rsync: [sender] send_files failed to open {fname}: {}\n",
                engine::local_copy::upstream_io_error(error),
            );
            self.emit_sender_diagnostic(writer, SenderDiagnostic::ErrorXfer, text)?;
        }
        self.decline_file(writer, ndx)
    }

    /// Records a mid-file source read error after the file has already been
    /// sent with a poisoned checksum.
    ///
    /// Unlike an open failure this carries no `MSG_NO_SEND`: upstream has
    /// already streamed the (partly zeroed) token stream and logged the item,
    /// so the receiver is expected to fail its checksum verify and redo the
    /// file. Only `IOERR_GENERAL` is set, which lands the run on exit 23.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:888-895`: `j = unmap_file(mbuf); if (j) { io_error |= IOERR_GENERAL;
    ///   rsyserr(FERROR_XFER, j, "read errors mapping %s", full_fname(fname)); }`
    pub(super) fn record_read_errors<W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
        error: &io::Error,
        path_display: &str,
    ) -> io::Result<()> {
        self.io_error |= super::io_error_flags::IOERR_GENERAL;
        let text = format!(
            "rsync: [sender] read errors mapping {}: {}\n",
            crate::full_fname::full_fname(path_display, self.full_fname_paths()),
            engine::local_copy::upstream_io_error(error),
        );
        self.emit_sender_diagnostic(writer, SenderDiagnostic::ErrorXfer, text)
    }

    /// Skips a source that has shrunk below its file-list length in append
    /// mode, warning and sending MSG_NO_SEND for protocol >= 30.
    ///
    /// Appending only ever extends a file, so a source now shorter than the
    /// length recorded when the file list was built would corrupt the
    /// destination. Upstream refuses to send it, warns with "skipped diminished
    /// file", and (protocol >= 30) sends MSG_NO_SEND so the receiver drops the
    /// pending entry. Unlike an open failure, a diminished skip sets no
    /// `io_error` bit and does not affect the exit code.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:841-849`: `if (append_mode > 0 && st.st_size < F_LENGTH(file))`
    ///   -> `rprintf(FWARNING, "skipped diminished file: %s\n", ...)` then
    ///   `send_msg_int(MSG_NO_SEND, ndx)`.
    pub(super) fn record_diminished_skip<W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
        ndx: i32,
        path_display: &str,
    ) -> io::Result<()> {
        // upstream: sender.c:841 - rprintf(FWARNING, "skipped diminished file: %s\n", ...)
        // full_fname quotes the path and appends the daemon module suffix.
        self.emit_sender_diagnostic(
            writer,
            SenderDiagnostic::Warning,
            format!(
                "skipped diminished file: {}\n",
                crate::full_fname::full_fname(path_display, self.full_fname_paths()),
            ),
        )?;
        self.decline_file(writer, ndx)
    }

    /// Emits itemize output when conditions are met.
    ///
    /// In client mode, writes the formatted itemize string directly to
    /// process stdout via the itemize callback, matching upstream's
    /// `rwrite()` `FCLIENT` path. In server mode (daemon/SSH) this is a
    /// no-op: the client-visible itemize row is owned by the receiver-side
    /// generator instead, so forwarding a sender-direction row here would
    /// duplicate every entry under `-ii`/`-vv`.
    ///
    /// Upstream `generator.c:671-672` emits when ANY of four OR'd conditions
    /// hold: significant flags set, `INFO_GTE(NAME, 2)`, `stdout_format_has_i
    /// > 1`, or an alternate basis name follows. Mirror the same semantic so
    /// unchanged entries (`iflags == 0`) still appear under `-vv` (the case
    /// the upstream `itemize.test` testsuite exercises with `-ivvplrtH`).
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:671-672` - emit gate: `(iflags & (SIGNIFICANT_ITEM_FLAGS
    ///   | ITEM_REPORT_XATTR)) || INFO_GTE(NAME, 2) || stdout_format_has_i > 1
    ///   || (xname && *xname)`
    /// - `sender.c:647` - `maybe_log_item()` for non-transfer items
    /// - `sender.c:884` - `log_item()` after file transfer
    /// - `log.c:626-636` - `rwrite()`: when `am_server`, sends MSG_INFO;
    ///   when `!am_server`, writes to stdout (FCLIENT)
    pub(super) fn maybe_emit_itemize<W: Write>(
        &self,
        writer: &mut super::super::writer::ServerWriter<W>,
        iflags: &super::item_flags::ItemFlags,
        ndx: usize,
        xname: Option<&[u8]>,
        itemize_cb: &mut Option<&mut dyn super::super::ItemizeCallback>,
    ) -> io::Result<()> {
        // upstream: sender.c:644 maybe_log_item / sender.c:884 log_item - a daemon
        // sender writes each processed entry to its module log file regardless of
        // the client's `-i`. Collect the FLOG row before the client-visible gate
        // below (which upstream reaches only when !am_server).
        self.record_daemon_log(ndx, iflags, xname);
        // upstream: log.c:1149-1150 - log_item renders `stdout_format` (a custom
        // `--out-format`) whenever it is set, independent of `-i`. So the sender
        // emits the itemize row under `-i` OR a custom out-format; the client
        // renders `line` (default) or its template (out-format).
        if !self.config.flags.info_flags.itemize && !self.config.flags.info_flags.out_format_active
        {
            return Ok(());
        }
        // upstream: generator.c:671-672 - the gate is the OR of four
        // conditions. Significant flags is the common case; INFO_GTE(NAME, 2)
        // makes `-vv` surface unchanged entries; `stdout_format_has_i > 1` is
        // the `-ii` "show even unchanged" knob (tracked as
        // `info_flags.itemize_unchanged`); ITEM_XNAME_FOLLOWS forces emission
        // when an alternate basis name trails. On a push the sender owns the
        // client-visible itemize (the remote generator forwards iflags over the
        // wire, generator.c:672-688), so honoring `itemize_unchanged` here keeps
        // `-ii` unchanged rows on the sole client-side print path.
        let force_emit = info_gte(InfoFlag::Name, 2)
            || self.config.flags.info_flags.itemize_unchanged
            || iflags.raw() & ItemFlags::ITEM_XNAME_FOLLOWS != 0;
        if !iflags.has_significant_flags() && !force_emit {
            return Ok(());
        }
        if ndx >= self.file_list.len() {
            return Ok(());
        }

        let entry = &self.file_list[ndx];
        let ctx = self.itemize_context();
        // Generator role is always the sender side. The wire xname carries the
        // hard-link leader for an ITEM_XNAME_FOLLOWS follower so `%L` can append
        // the ` => leader` suffix (upstream sender.c:644 maybe_log_item passes
        // the xname buffer as the hlink arg to log_item -> log.c:955-958).
        let line = super::itemize::format_itemize_line(iflags, entry, true, &ctx, xname);

        if self.config.connection.client_mode {
            // upstream: log.c:1149-1150 - when !am_server, rwrite() sends FCLIENT
            // to stdout. In a pull the local client is the receiver and this
            // Generator(sender) callback path surfaces the client-side row.
            if let Some(cb) = itemize_cb.as_mut() {
                // Hand the callback the structured row (the 11-char `%i` plus the
                // entry metadata) so a client rendering a custom `--out-format`
                // can rebuild a rich event; the default impl prints `line`.
                let itemize = super::itemize::format_iflags(iflags, entry, true, &ctx);
                // upstream: log.c `%f` joins F_PATHNAME(file) with the name on a
                // push (am_sender); source_prefix_for supplies the equivalent full
                // source path, or None off the sender path (falls back to %n).
                let source_prefix = self.source_prefix_for(ndx);
                let row = super::itemize::build_itemize_row(
                    entry,
                    iflags,
                    &line,
                    &itemize,
                    source_prefix.as_deref(),
                    self.transfer_byte_counts(iflags),
                );
                cb.on_itemize_row(&row);
            }
        } else {
            // upstream: sender.c:555 - `itemizing = am_server ?
            // logfile_format_has_i : stdout_format_has_i`. On a server-sender
            // (am_server) with no `--log-file-format`, logfile_format_has_i == 0,
            // so the sender emits no client-visible itemize at all:
            // maybe_log_item (log.c:1155-1170) only ever reaches
            // log_item(FLOG, ...), a local `--log-file` artifact, never an
            // MSG_INFO forward to the client. The client-visible itemize is
            // owned by the receiver-side generator (receiver/mod.rs::emit_itemize).
            // Forwarding a sender-direction row here duplicated every
            // transferred file under `-ii`/`-vv` over a remote shell (the
            // upstream `exclude-lsh` pull leg emitted both `>f` and `<f`).
            let _ = writer;
        }
        Ok(())
    }

    /// Emits the client-visible per-file line for entry `ndx`: the `-i` itemize
    /// row (via [`Self::maybe_emit_itemize`]) and/or the plain-`-v` name line
    /// (via [`Self::maybe_emit_name`]). The two are mutually exclusive - under
    /// `-i` the itemize row carries `%n%L` and the bare-name path early-returns,
    /// so calling both is safe and keeps one call site per transfer stage.
    ///
    /// `is_transfer` marks a data-transfer item, which is always named under
    /// `-v`; a non-transfer item (dir, symlink, unchanged) is named only when it
    /// carries significant iflags.
    pub(super) fn emit_client_item<W: Write>(
        &self,
        writer: &mut super::super::writer::ServerWriter<W>,
        iflags: &super::item_flags::ItemFlags,
        ndx: usize,
        xname: Option<&[u8]>,
        itemize_cb: &mut Option<&mut dyn super::super::ItemizeCallback>,
        is_transfer: bool,
    ) -> io::Result<()> {
        self.maybe_emit_itemize(writer, iflags, ndx, xname, itemize_cb)?;
        self.maybe_emit_name(iflags, ndx, xname, itemize_cb, is_transfer)
    }

    /// Reports whether a transferred file's client line is logged before its
    /// data rather than after it.
    ///
    /// upstream: options.c:2975-2995 - `log_before_transfer = !am_server` for
    /// plain `-v` and `-i`; sender.c:871-872 then logs with `FCLIENT` ahead of
    /// `match_sums()`. A custom `--out-format` keeps the after-transfer row,
    /// since its `%b`/`%c`/`%C` codes need the transferred byte counts.
    pub(super) fn logs_before_transfer(&self) -> bool {
        self.config.connection.client_mode && !self.config.flags.info_flags.out_format_active
    }

    /// Emits a plain-`-v` name line for entry `ndx` to the client's stdout,
    /// mirroring upstream `log_item(FCLIENT, ...)` with the default
    /// `stdout_format = "%n%L"`.
    ///
    /// A no-op unless the local side is the client (`!am_server`), NAME is at
    /// least 1, and `-i` is off (under `-i` the itemize row already carries the
    /// name).
    /// Non-transfer items are named only when significant, matching upstream's
    /// `maybe_log_item` gate.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:873-885` - `log_item(FCLIENT, ...)` prints each file's name.
    /// - `log.c:1145-1170` - `log_item()` renders via `stdout_format`;
    ///   `maybe_log_item()` gates non-transfer items on significant iflags.
    /// - `options.c:2992-2994` - `INFO_GTE(NAME, 1)` sets `stdout_format =
    ///   "%n%L"`, so `-P` (which raises NAME, options.c:2991-2993) names entries
    ///   without `-v`.
    pub(super) fn maybe_emit_name(
        &self,
        iflags: &super::item_flags::ItemFlags,
        ndx: usize,
        xname: Option<&[u8]>,
        itemize_cb: &mut Option<&mut dyn super::super::ItemizeCallback>,
        is_transfer: bool,
    ) -> io::Result<()> {
        // Under `-i` (or a custom `--out-format`, which emits the full itemize
        // row via maybe_emit_itemize) the row already carries `%n%L`; only plain
        // `-v` without either prints a bare name here.
        if self.config.flags.info_flags.itemize
            || self.config.flags.info_flags.out_format_active
            || !info_gte(InfoFlag::Name, 1)
        {
            return Ok(());
        }
        // upstream: log.c:1149 - rwrite() forwards FCLIENT to stdout only when
        // !am_server. A server-sender's names are owned by the peer receiver.
        if !self.config.connection.client_mode {
            return Ok(());
        }
        if ndx >= self.file_list.len() {
            return Ok(());
        }
        let entry = &self.file_list[ndx];
        // upstream: log.c:1157-1166 maybe_log_item - without `-i`, `itemizing`
        // is 0, so a non-transfer item is named only for a significant local
        // change, a non-empty xname, or a directory with significant iflags.
        // A regular file whose attributes alone changed prints nothing; a
        // data-transfer item is always named.
        if !is_transfer {
            let significant =
                iflags.raw() & super::item_flags::ItemFlags::SIGNIFICANT_ITEM_FLAGS != 0;
            let local_change =
                iflags.raw() & super::item_flags::ItemFlags::ITEM_LOCAL_CHANGE != 0 && significant;
            let has_xname = xname.is_some_and(|name| !name.is_empty());
            if !(local_change || has_xname || (entry.is_dir() && significant)) {
                return Ok(());
            }
        }
        let line = super::itemize::format_name_line(entry, xname, iflags);
        if let Some(cb) = itemize_cb.as_mut() {
            // Provide the structured row for custom-`--out-format` clients; a
            // plain-`-v` client's default callback still prints the bare name.
            // `%i` is computed for the row even on the name path so a template
            // mixing `%i` with other codes renders the correct itemize string.
            let ctx = self.itemize_context();
            let itemize = super::itemize::format_iflags(iflags, entry, true, &ctx);
            let source_prefix = self.source_prefix_for(ndx);
            let row = super::itemize::build_itemize_row(
                entry,
                iflags,
                &line,
                &itemize,
                source_prefix.as_deref(),
                self.transfer_byte_counts(iflags),
            );
            cb.on_itemize_row(&row);
        }
        Ok(())
    }

    /// Sends the file list to the receiver.
    ///
    /// Encodes file entries using the configured `FileListWriter`, writes them to
    /// the wire, appends the io_error marker if any errors were accumulated during
    /// building, and caches the writer for INC_RECURSE sub-list continuation.
    ///
    /// When INC_RECURSE is active, only the initial segment is sent here; remaining
    /// per-directory segments are dispatched by `encode_and_send_segment` via the
    /// `SegmentScheduler` during the transfer loop.
    ///
    /// Returns the total file list length (all segments).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2827` - `send_file_list()` main entry point
    /// - `flist.c:2881` - `write_int(f, io_error)` end marker with SAFE_FILE_LIST
    pub fn send_file_list<W: Write>(&mut self, writer: &mut W) -> io::Result<usize> {
        let _t = PhaseTimer::new("file-list-send");
        // upstream: stats.flist_xfertime
        let entry_instant = Instant::now();
        self.timing.flist_xfer_start = Some(entry_instant);

        let mut flist_writer = self.build_flist_writer();

        // Set first_ndx so the writer can distinguish abbreviated vs
        // unabbreviated hardlink followers (leader in same vs previous segment).
        // upstream: flist.c:send_file_entry() uses first_ndx parameter
        flist_writer.set_first_ndx(self.incremental.ndx_map.first_ndx_start());

        // Wrap the wire writer in a first-byte latency probe. Cost is one
        // branch per buffered write call - no per-entry sampling.
        // upstream: flist.c send_file_list / send_dir_name first-byte timing
        let mut probed = FirstByteWriter::new(writer, entry_instant);

        // When INC_RECURSE, only send initial segment entries; the rest
        // are sent via the SegmentScheduler during the transfer loop.
        let count = self
            .incremental
            .initial_segment_count
            .unwrap_or(self.file_list.len());
        // upstream: flist.c:2865-2869 - the list, and under INC_RECURSE the
        // separate dir_flist, start with room for FLIST_START_LARGE entries.
        let mut growth = FlistGrowth::default();
        growth.expand(FLIST_START_LARGE, ProcessRole::Sender)?;
        if self.inc_recurse() {
            self.incremental
                .dir_flist_growth
                .expand(FLIST_START_LARGE, ProcessRole::Sender)?;
        }
        self.fill_flist_checksums(0..count)?;
        // upstream: flist.c:3086-3107 - entries go out in the order the walk made
        // them; the list is sorted only afterwards (flist.c:3162).
        for i in self.send_order(0..count) {
            self.send_flist_entry(i, &mut flist_writer, &mut probed)?;
            let entry = &self.file_list[i];
            // upstream: flist.c:751-767,1019-1020 - send_file_entry() tallies the
            // per-type counts and total_size as each entry is written.
            self.flist_send_stats.record(entry);
            // upstream: flist.c:2171 - send_file_name() grows the list after
            // sending each entry.
            growth.push(ProcessRole::Sender)?;
        }

        // upstream: flist.c:3127-3134 - `if (io_error == 0 || ignore_errors)
        // write_end_of_flist(f, 0); else if (use_safe_inc_flist)
        // write_end_of_flist(f, 1); ...`. --ignore-errors suppresses the value
        // exactly as it does on the pre-30 path (send_io_error_flag above,
        // flist.c:3171 `write_int(f, ignore_errors ? 0 : io_error)`): the
        // operator asked for scan errors not to steer the peer's delete pass,
        // and that request applies to both eras of the wire encoding. The
        // `use_safe_inc_flist` half of upstream's rule lives inside
        // `FileListWriter::write_end`, which emits the marker only when the
        // peer negotiated a safe file list.
        let io_error_for_end = if self.io_error != 0 && !self.config.deletion.ignore_errors {
            Some(self.io_error)
        } else {
            None
        };
        // No flush here. Upstream send_file_list() only buffers: client_run()
        // flushes once after it returns (main.c:1520) and do_server_sender()
        // leaves it to the first blocking read in send_files() (main.c:1049).
        // The list, the id lists, the io_error word and an INC_RECURSE
        // NDX_FLIST_EOF (flist.c:3195) therefore reach the peer in one write.
        // Flushing here would split them: a receiver that fails right after
        // reading the list (e.g. it cannot create the destination) exits before
        // the second write, which then hits EPIPE and reports RERR_SOCKETIO
        // where upstream reads EOF and reports RERR_STREAMIO.
        flist_writer.write_end(&mut probed, io_error_for_end)?;
        if self.inc_recurse() {
            // upstream: flist.c:3189 - add_dirs_to_tree(-1, flist, ...)
            self.grow_dir_flist(0..count)?;
        }

        // upstream: flist.c:3181-3184 - dump the (initial) flist at
        // DEBUG_GTE(FLIST, 3), then `send_file_list done` at level 2. The
        // bases slice is clamped rather than indexed: tests seed `file_list`
        // without the parallel `source_bases`, and a dump must never panic.
        protocol::flist::output_flist(
            protocol::flist::ProcessRole::Sender,
            &self.file_list.as_slice()[..count],
            self.incremental.ndx_map.first_ndx_start(),
            Some(&self.shown_source_bases(0..count.min(self.source_bases.len()))),
            true,
        );
        protocol::flist::trace_send_file_list_done();
        // upstream: flist.c:3447-3453 - without INC_RECURSE the whole list is
        // now sent, so the sender sets flist_eof here; under INC_RECURSE the
        // marker is only set when `send_flist_eof` writes NDX_FLIST_EOF.
        if self.incremental.initial_segment_count.is_none() {
            protocol::flist::trace_flist_eof(protocol::flist::ProcessRole::Sender);
        }

        let first_byte_latency = probed.first_byte_latency();

        // upstream: flist.c:send_file_entry() uses static variables - cache writer
        // to preserve compression state across sub-lists.
        self.incremental.flist_writer_cache = Some(flist_writer);

        self.timing.flist_xfer_end = Some(Instant::now());
        self.timing.flist_first_byte_latency = first_byte_latency;

        Ok(self.file_list.len())
    }

    /// Encodes and sends a single file list sub-segment to the wire.
    ///
    /// Wire format per upstream `flist.c:send_extra_file_list()`:
    /// 1. Write `NDX_FLIST_OFFSET - parent_dir_ndx` (varint)
    /// 2. Write file entries for this segment
    /// 3. Write end-of-list marker (0 byte)
    /// 4. Update NDX translation table
    ///
    /// Updates the `SEGMENT_DISPATCH_CALLS` / `SEGMENT_DISPATCH_ELAPSED_NS`
    /// counters used for the INC_RECURSE diagnostics. The timer wraps
    /// the entire body so the zero-entry early-return path is still accounted
    /// for in the per-transfer dispatch count.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:send_extra_file_list()` - sends one directory's entries
    /// - `flist.c:3614` - `ndx_start = prev->ndx_start + prev->used + 1`
    pub(super) fn encode_and_send_segment<W: Write>(
        &mut self,
        writer: &mut W,
        segment: &super::PendingSegment,
        flist_writer: &mut protocol::flist::FileListWriter,
        ndx_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        let started = Instant::now();
        let result = self.encode_and_send_segment_inner(writer, segment, flist_writer, ndx_codec);
        super::record_segment_dispatch(started.elapsed());
        result
    }

    /// The I/O error word a sub-list's end-of-list trailer carries: the
    /// current `io_error` once it has moved since this round of sub-lists
    /// began, else none.
    ///
    /// A peer that cannot read the word (protocol 30 without `CF_SAFE_FLIST`)
    /// gets a plain trailer, except under `--delete-during`/`--delete-delay`,
    /// where its receiver would delete on an incomplete list: the sender dies
    /// with `RERR_UNSUPPORTED` instead.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2774-2781` - `send_extra_file_list()` trailer choice
    /// - `flist.c:2635-2643` - `fatal_unsafe_io_error()`
    fn sublist_trailer_io_error(
        &self,
        flist_writer: &protocol::flist::FileListWriter,
    ) -> io::Result<Option<i32>> {
        if self.io_error == self.incremental.sublist_io_error_base
            || self.config.deletion.ignore_errors
        {
            return Ok(None);
        }
        if flist_writer.use_safe_file_list() {
            return Ok(Some(self.io_error));
        }
        match self.delete_during_mode() {
            Some(mode) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "FATAL I/O ERROR: dying to avoid a --delete-{mode} issue with a pre-3.0.7 receiver. {}{}",
                    crate::role_trailer::error_location!(),
                    crate::role_trailer::sender()
                ),
            )),
            None => Ok(None),
        }
    }

    /// Upstream's `delete_during` as the option name it prints: `during` for
    /// `--delete`/`--delete-during` (value 1) and `delay` for `--delete-delay`
    /// (value 2); `None` for no deletion or a before/after pass.
    ///
    /// upstream: options.c `delete_during`, compat.c:699-704
    fn delete_during_mode(&self) -> Option<&'static str> {
        let deletion = &self.config.deletion;
        if !self.config.flags.delete || deletion.delete_before || deletion.delete_after {
            None
        } else if deletion.late_delete {
            Some("delay")
        } else {
            Some("during")
        }
    }

    /// Body of [`Self::encode_and_send_segment`] without the timing wrapper,
    /// so the counter updates remain in a single place and the elapsed window
    /// excludes only the `Instant::now()` pair itself.
    ///
    /// Upstream always sends the NDX header and end-of-flist marker even for
    /// empty directories (flist.c:2448,2463-2470). Skipping them for count==0
    /// desynchronises `flist_done_remaining` from the receiver's NDX_DONE
    /// stream, causing a phase-transition NDX_DONE to be consumed as a
    /// flist-free echo.
    fn encode_and_send_segment_inner<W: Write>(
        &mut self,
        writer: &mut W,
        segment: &super::PendingSegment,
        flist_writer: &mut protocol::flist::FileListWriter,
        ndx_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        // Append the sub-list to the NDX map. The map owns the `+1` gap rule
        // (flist.c:3614) and the owning directory's flat index, so the gap NDX
        // `seg_ndx_start - 1` resolves to that directory rather than to the
        // trailing file of the previous segment.
        let seg_ndx_start = self.incremental.ndx_map.push_sublist(
            segment.flist_start,
            segment.count,
            segment.parent_flat_idx as i32,
        );

        // Signal new sub-list to receiver.
        // upstream: flist.c:2752 - write_ndx(f, NDX_FLIST_OFFSET - dir_ndx)
        ndx_codec.write_ndx(writer, NDX_FLIST_OFFSET - segment.parent_dir_ndx)?;

        // Set first_ndx so abbreviated vs unabbreviated followers are
        // correctly distinguished for this segment.
        // upstream: flist.c:send_file_entry() line 901
        flist_writer.set_first_ndx(seg_ndx_start);

        // Write file entries from the reordered file_list. Each sub-list is a
        // fresh list (flist.c:2745 flist_new) grown one entry at a time, in
        // readdir order (send_directory(), flist.c:2485-2509), and sorted only
        // once sent (flist.c:2790).
        let end = segment.flist_start + segment.count;
        self.fill_flist_checksums(segment.flist_start..end)?;
        let mut growth = FlistGrowth::default();
        for i in self.send_order(segment.flist_start..end) {
            self.send_flist_entry(i, flist_writer, writer)?;
            let entry = &self.file_list[i];
            // upstream: flist.c:751-767,1019-1020 - send_file_entry() tallies the
            // per-type counts and total_size as each entry is written.
            self.flist_send_stats.record(entry);
            // upstream: flist.c:2171 - send_file_name()'s flist_expand().
            growth.push(ProcessRole::Sender)?;
        }

        let trailer_io_error = self.sublist_trailer_io_error(flist_writer)?;
        flist_writer.write_end(writer, trailer_io_error)?;
        // upstream: flist.c:2792 - add_dirs_to_tree(send_dir_ndx, flist, ...)
        self.grow_dir_flist(segment.flist_start..end)?;

        // upstream: flist.c:2798 - send_extra_file_list() dumps each sub-list
        // at DEBUG_GTE(FLIST, 3). The bases slice is clamped rather than
        // indexed: tests seed `file_list` without the parallel `source_bases`,
        // and a dump must never panic.
        protocol::flist::output_flist(
            protocol::flist::ProcessRole::Sender,
            &self.file_list.as_slice()[segment.flist_start..end],
            seg_ndx_start,
            Some(&self.shown_source_bases(segment.flist_start..end)),
            true,
        );

        Ok(())
    }

    /// Appends the directories in `range` of the file list to the sender's
    /// `dir_flist`, refusing at `--max-alloc` as upstream's `my_alloc()` does.
    ///
    /// upstream: flist.c:2275 - add_dirs_to_tree() `flist_expand(dir_flist, dir_cnt)`
    fn grow_dir_flist(&mut self, range: Range<usize>) -> io::Result<()> {
        let dirs = self.file_list.as_slice()[range]
            .iter()
            .filter(|entry| entry.is_dir())
            .count();
        self.incremental
            .dir_flist_growth
            .append(dirs, ProcessRole::Sender)
    }

    /// Writes file-list entry `index` with the ACLs and owner names it sends.
    ///
    /// upstream: flist.c:send_file_entry() - one entry, its owner names from
    /// `add_uid()`/`add_gid()` and its ACLs (`send_acl()`, flist.c:675).
    pub(super) fn send_flist_entry<W: Write>(
        &mut self,
        index: usize,
        flist_writer: &mut protocol::flist::FileListWriter,
        out: &mut W,
    ) -> io::Result<()> {
        let entry = &self.file_list[index];
        self.prepare_pending_acl(entry, index, flist_writer);
        self.prepare_pending_owner_names(entry, flist_writer)?;
        flist_writer.write_entry(out, entry)?;
        // upstream: flist.c:2163 - `F_XATTR(file) = send_xattr(f, &sx)`. Only
        // an entry that read xattrs can be asked for a value, and it already
        // holds the extras the index lives in.
        let entry = &mut self.file_list[index];
        if let Some(xattr_index) = flist_writer.written_xattr_index()
            && entry.xattr_list().is_some()
        {
            entry.set_xattr_ndx(xattr_index);
        }
        Ok(())
    }

    /// Looks up the owner names the writer will send inline for `entry`.
    ///
    /// Only an owner id's first sighting under INC_RECURSE sends its name, so
    /// the lookup runs once per id and the entry itself holds no name.
    ///
    /// # Errors
    ///
    /// A name converter that could not answer stops the file list; only a
    /// host-database miss means "this id has no name" (clientserver.c:1380,
    /// :1387).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:808-821` - `user_name = add_uid(uid)` / `group_name =
    ///   add_gid(gid)` as each entry is sent.
    /// - `uidlist.c:373-404` - `add_uid()` / `add_gid()` look the name up on
    ///   the id's first sighting and return NULL afterwards.
    #[cfg(unix)]
    fn prepare_pending_owner_names(
        &self,
        entry: &protocol::flist::FileEntry,
        flist_writer: &mut protocol::flist::FileListWriter,
    ) -> io::Result<()> {
        use metadata::id_lookup::{
            lookup_group_name_cached, lookup_user_name_cached, no_id_unless_converter_failed,
        };

        if !self.config.flags.numeric_ids.is_off() {
            return Ok(());
        }
        let user = match entry.uid() {
            Some(uid) if flist_writer.needs_user_name(uid) => {
                no_id_unless_converter_failed(lookup_user_name_cached(uid))?
                    .and_then(|name| String::from_utf8(name).ok())
            }
            _ => None,
        };
        let group = match entry.gid() {
            Some(gid) if flist_writer.needs_group_name(gid) => {
                no_id_unless_converter_failed(lookup_group_name_cached(gid))?
                    .and_then(|name| String::from_utf8(name).ok())
            }
            _ => None,
        };
        flist_writer.set_pending_owner_names(user, group);
        Ok(())
    }

    /// No-op on non-Unix platforms: entries carry no owner ids to name.
    #[cfg(not(unix))]
    fn prepare_pending_owner_names(
        &self,
        _entry: &protocol::flist::FileEntry,
        _flist_writer: &mut protocol::flist::FileListWriter,
    ) -> io::Result<()> {
        Ok(())
    }

    /// Reads filesystem ACLs and sets them on the writer for the next entry.
    ///
    /// When `--acls` is enabled and the entry is not a symlink, passes the
    /// access ACL (and default ACL for directories) `create_entry()` read to
    /// the writer via `set_pending_acl`; builds without that read read them
    /// here. The writer will strip base permission entries before sending.
    ///
    /// Updates the `PREPARE_ACL_CALLS` / `PREPARE_ACL_ELAPSED_NS` counters
    /// used for the INC_RECURSE diagnostics. The timer wraps the entire
    /// body so the no-op early-return path is still accounted for in the
    /// per-segment call count.
    ///
    /// # Upstream Reference
    ///
    /// Mirrors `flist.c:2122-2129` where `get_acl()` reads filesystem ACLs
    /// and `flist.c:2157` where `send_acl()` strips and sends them.
    fn prepare_pending_acl(
        &self,
        entry: &protocol::flist::FileEntry,
        index: usize,
        flist_writer: &mut protocol::flist::FileListWriter,
    ) {
        let started = Instant::now();
        self.prepare_pending_acl_inner(entry, index, flist_writer);
        super::record_prepare_acl(started.elapsed());
    }

    /// Body of [`Self::prepare_pending_acl`] without the timing wrapper, so
    /// the counter updates remain in a single place and the elapsed window
    /// excludes only the `Instant::now()` pair itself.
    fn prepare_pending_acl_inner(
        &self,
        entry: &protocol::flist::FileEntry,
        index: usize,
        flist_writer: &mut protocol::flist::FileListWriter,
    ) {
        if !self.config.flags.acls || entry.is_symlink() {
            return;
        }

        let kept = entry
            .sender_acl_slot()
            .and_then(|slot| self.sender_acl_table.borrow().get(slot).cloned());
        let (access_acl, default_acl) = match kept {
            Some(acls) => acls,
            // create_entry() read the ACLs and kept none: they are the mode's.
            #[cfg(all(
                feature = "acl",
                any(target_os = "linux", target_os = "macos", target_os = "freebsd")
            ))]
            None => {
                let _ = index;
                super::file_list::implied_acls(entry.mode(), entry.is_dir(), self.config.fake_super)
            }
            #[cfg(not(all(
                feature = "acl",
                any(target_os = "linux", target_os = "macos", target_os = "freebsd")
            )))]
            None => {
                let full_path = self.reconstruct_source_path(index);
                let mode = entry.mode();
                // upstream: acls.c:787-788 - read access ACL
                let access = self.read_source_acl(&full_path, mode, false);
                // upstream: acls.c:793-797 - read default ACL for directories
                let default = entry
                    .is_dir()
                    .then(|| self.read_source_acl(&full_path, mode, true));
                (access, default)
            }
        };
        flist_writer.set_pending_acl(access_acl, default_acl);
    }

    /// Reads the ACL this sender transmits for a source path.
    ///
    /// Under `--fake-super` that is the `%aacl`/`%dacl` stash alone; a corrupt
    /// stash sends the empty ACL.
    ///
    /// # Upstream Reference
    ///
    /// `get_rsync_acl()` (`acls.c:601-609`) via [`metadata::read_sender_acl`].
    /// A corrupt stash makes upstream's `get_acl()` fail and
    /// `send_file_name()` drop the entry (`flist.c:2122-2129`). Only builds
    /// without the ACL read in `create_entry()` come here (no `acl` feature,
    /// or a platform other than Linux, macOS and FreeBSD), and they do not
    /// drop entries on an ACL read error.
    #[cfg(not(all(
        feature = "acl",
        any(target_os = "linux", target_os = "macos", target_os = "freebsd")
    )))]
    fn read_source_acl(
        &self,
        full_path: &std::path::Path,
        mode: u32,
        is_default: bool,
    ) -> protocol::acl::RsyncAcl {
        metadata::read_sender_acl(full_path, mode, is_default, self.config.fake_super)
            .unwrap_or_default()
    }

    /// Sends `NDX_FLIST_EOF`, marking incremental sending as complete.
    ///
    /// Leaves the marker buffered like upstream's `write_ndx()`: every caller
    /// flushes before its next blocking read, so the marker shares that write
    /// instead of costing a syscall of its own.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3446-3457` - NDX_FLIST_EOF dispatch
    pub(super) fn send_flist_eof<W: Write>(
        &mut self,
        writer: &mut W,
        ndx_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        ndx_codec.write_ndx(writer, NDX_FLIST_EOF)?;
        self.incremental.flist_eof_sent = true;
        // upstream: flist.c:2809 - the sender prints `[sender] flist_eof=1` at
        // DEBUG_GTE(FLIST, 3) as it writes NDX_FLIST_EOF.
        protocol::flist::trace_flist_eof(protocol::flist::ProcessRole::Sender);
        Ok(())
    }
}

/// Refuses a signature whose arrays upstream's allocator would not grant.
///
/// `receive_sums()` allocates the block array and then the strong-sum array
/// from the peer-declared count; `my_alloc()` exits `RERR_MALLOC` (22) once
/// `num >= max_alloc / size`, naming the allocation's line. An empty
/// signature allocates nothing.
///
/// upstream: sender.c:377-379 receive_sums(), util2.c:73-80 my_alloc(),
/// rsync.h:1048-1054 struct sum_buf
pub(crate) fn refuse_sum_allocation(sum_head: &SumHead, xfer_sum_len: u32) -> io::Result<()> {
    // sizeof (struct sum_buf): OFF_T, int32, uint32, int32 and short, padded
    // to the OFF_T alignment.
    const SUM_BUF_SIZE: usize = 24;
    let count = sum_head.count as usize;
    if count == 0 {
        return Ok(());
    }
    let max_alloc = protocol::effective_max_alloc();
    let line = if count >= max_alloc / SUM_BUF_SIZE {
        364
    } else if count.saturating_mul(xfer_sum_len as usize) >= max_alloc {
        365
    } else {
        return Ok(());
    };
    Err(protocol::malloc_failure(format!(
        "[sender] exceeded --max-alloc={max_alloc} setting (file=sender.c, line={line})"
    )))
}

/// Reads signature blocks from the receiver.
///
/// After reading sum_head, this reads the rolling and strong checksums for each block.
/// When sum_head.count is 0, returns an empty Vec (whole-file transfer).
///
/// This is the keepalive-free form of [`read_signature_blocks_keepalive`], which
/// the live sender loop uses so a slow read on an older protocol does not trip
/// the peer's `--timeout`.
///
/// # Upstream Reference
///
/// - `sender.c:403` - `receive_sums()` reads signature blocks
/// - `match.c:491` - Block format: rolling_sum (4 bytes) + strong_sum (s2length bytes)
pub fn read_signature_blocks<R: Read>(
    reader: &mut R,
    sum_head: &SumHead,
) -> io::Result<Vec<SignatureBlock>> {
    let mut blocks = Vec::new();
    read_signature_blocks_keepalive(reader, sum_head, 0, &mut blocks, || Ok(()))?;
    Ok(blocks)
}

/// Reads signature blocks from the receiver into `blocks`, poking a keepalive
/// every `lull_mod` blocks so a large/slow checksum read does not exceed the
/// peer's I/O timeout.
///
/// `blocks` is cleared first, so a sender can pass the same buffer for every
/// file. Each block is stored with its final length, the last one taking the
/// `sum_head` remainder when it is non-zero, and with its strong sum inline:
/// no per-block allocation is made.
///
/// `on_lull` is invoked once every `lull_mod` blocks (starting at block 0), or
/// never when `lull_mod` is 0. It maps to upstream's `maybe_send_keepalive()`,
/// which itself only emits an empty `MSG_DATA` frame once a full `allowed_lull`
/// has elapsed with no output - so passing a keepalive closure is wire-neutral
/// until the lull actually fires.
///
/// # Upstream Reference
///
/// - `sender.c:354` - `receive_sums()`; `lull_mod = protocol_version >= 31 ? 0 : allowed_lull * 5`
/// - `sender.c:377-390` - one `sums` array plus one flat `sum2_array` per file,
///   with `sums[i].len` set as each block is read
/// - `sender.c:398-399` - `if (lull_mod && !(i % lull_mod)) maybe_send_keepalive(time(NULL), True)`
/// - `io.c:1777` - `maybe_send_keepalive()` gates the actual emission on `allowed_lull`
/// - `match.c:491` - Block format: rolling_sum (4 bytes) + strong_sum (s2length bytes)
pub fn read_signature_blocks_keepalive<R, F>(
    reader: &mut R,
    sum_head: &SumHead,
    lull_mod: u32,
    blocks: &mut Vec<SignatureBlock>,
    mut on_lull: F,
) -> io::Result<()>
where
    R: Read,
    F: FnMut() -> io::Result<()>,
{
    // upstream: sender.c:362-364 - `receive_sums()` reports the header it just
    // read, before the block loop, and does so even for an empty signature.
    matching::trace_deltasum::trace_receive_sums_head(
        u64::from(sum_head.count),
        sum_head.blength as usize,
        sum_head.remainder,
    );

    blocks.clear();
    if sum_head.is_empty() {
        // No basis file (count=0), whole-file transfer - no blocks to read
        return Ok(());
    }

    blocks.reserve(sum_head.count as usize);
    let mut strong_buf = [0u8; DigestBuf::MAX_LEN];
    let strong_sum = strong_buf
        .get_mut(..sum_head.s2length as usize)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "strong sum length {} exceeds {}",
                    sum_head.s2length,
                    DigestBuf::MAX_LEN
                ),
            )
        })?;
    // upstream: sender.c:392-395 - the per-block offset the trace reports is
    // the running sum of block lengths, with the remainder applying to the
    // last block only.
    let mut block_offset = 0u64;

    for i in 0..sum_head.count {
        // Read rolling checksum (4 bytes LE)
        let mut rolling_bytes = [0u8; 4];
        reader.read_exact(&mut rolling_bytes)?;
        let rolling_sum = u32::from_le_bytes(rolling_bytes);

        reader.read_exact(strong_sum)?;

        // upstream: sender.c:388-389 - the last block takes the remainder when
        // it is non-zero; every other block spans a full blength.
        let block_len = if i + 1 == sum_head.count && sum_head.remainder != 0 {
            sum_head.remainder as usize
        } else {
            sum_head.blength as usize
        };
        // upstream: sender.c:397-401
        matching::trace_deltasum::trace_receive_sums_chunk(
            u64::from(i),
            block_len,
            block_offset,
            rolling_sum,
        );
        block_offset += block_len as u64;

        blocks.push(SignatureBlock::from_raw_parts(
            u64::from(i),
            RollingDigest::from_value(rolling_sum, block_len),
            strong_sum,
        ));

        // upstream: sender.c:394 - if (lull_mod && !(i % lull_mod))
        //     maybe_send_keepalive(time(NULL), True);
        // Poke a keepalive at the same cadence so a long checksum read on an
        // older protocol keeps the write side alive.
        if lull_mod != 0 && i % lull_mod == 0 {
            on_lull()?;
        }
    }

    Ok(())
}

/// Derives upstream's signature-read keepalive cadence for a sender.
///
/// Returns the number of blocks between keepalive pokes, or 0 to disable them.
/// Keepalives are only needed on protocols below 31; newer protocols multiplex
/// the checksum stream so the sender's read no longer starves the write side.
///
/// # Upstream Reference
///
/// - `sender.c:354` - `int lull_mod = protocol_version >= 31 ? 0 : allowed_lull * 5;`
///   (`allowed_lull` is in seconds, derived from `--timeout` at io.c:1395).
#[must_use]
pub fn signature_read_lull_mod(protocol: ProtocolVersion, allowed_lull: Option<Duration>) -> u32 {
    if protocol.as_u8() >= 31 {
        return 0;
    }
    match allowed_lull {
        Some(lull) => u32::try_from(lull.as_secs())
            .unwrap_or(u32::MAX)
            .saturating_mul(5),
        None => 0,
    }
}

/// Calculates duration in milliseconds between two optional timestamps.
///
/// Returns 0 if either timestamp is `None`.
///
/// # Usage
///
/// Used for calculating `flist_buildtime` and `flist_xfertime` statistics
/// sent to the client during protocol finalization.
#[must_use]
pub fn calculate_duration_ms(start: Option<Instant>, end: Option<Instant>) -> u64 {
    match (start, end) {
        (Some(s), Some(e)) => e.duration_since(s).as_millis() as u64,
        _ => 0,
    }
}

/// `Write` adapter that records the elapsed time until the first non-empty
/// write reaches the underlying writer.
///
/// Used by [`GeneratorContext::send_file_list`] to instrument the gap between
/// function entry and the first wire byte. This is INC_RECURSE diagnostic
/// counter - the receiver-visible startup latency of the file
/// list stream.
///
/// upstream: flist.c send_file_list / send_dir_name first-byte timing
struct FirstByteWriter<'w, W: Write> {
    inner: &'w mut W,
    entry: Instant,
    first_byte_latency: Option<Duration>,
}

impl<'w, W: Write> FirstByteWriter<'w, W> {
    fn new(inner: &'w mut W, entry: Instant) -> Self {
        Self {
            inner,
            entry,
            first_byte_latency: None,
        }
    }

    fn first_byte_latency(&self) -> Option<Duration> {
        self.first_byte_latency
    }

    fn record(&mut self, n: usize) {
        if n > 0 && self.first_byte_latency.is_none() {
            self.first_byte_latency = Some(self.entry.elapsed());
        }
    }
}

impl<W: Write> Write for FirstByteWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.record(n);
        Ok(n)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        let n = self.inner.write_vectored(bufs)?;
        self.record(n);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A generator xattr request the sender has read: the shared file-list
/// xattr list it applies to, `None` when the entry sent no list.
#[derive(Debug)]
pub(super) struct XattrRequest {
    list: Option<u32>,
    /// Whether any item of the list waits for its value.
    #[cfg(all(unix, feature = "xattr"))]
    asks_for_values: bool,
    /// The held directory and leaf name to read the values by.
    #[cfg(all(unix, feature = "xattr"))]
    parent: Option<(std::os::fd::OwnedFd, std::ffi::OsString)>,
}

#[cfg(all(unix, feature = "xattr"))]
impl XattrRequest {
    pub(super) const fn asks_for_values(&self) -> bool {
        self.asks_for_values
    }

    /// Reads the requested values by the leaf name in the held directory.
    pub(super) fn read_beneath(&mut self, parent: (std::os::fd::OwnedFd, std::ffi::OsString)) {
        self.parent = Some(parent);
    }
}
