//! File list reading (decoding) from the rsync wire format.
//!
//! This module implements the receiver side of file list exchange, decoding
//! file entries as they arrive from the sender. The reader maintains compression
//! state to handle fields that are omitted when they match the previous entry.
//!
//! # Upstream Reference
//!
//! See `flist.c:recv_file_entry()` for the canonical wire format decoding.

#[cfg(feature = "tokio-transfer")]
mod async_read;
mod del_hier;
mod extras;
mod flags;
mod metadata;
mod name;
mod step;
#[cfg(test)]
mod tests;

#[cfg(feature = "tokio-transfer")]
pub use async_read::read_entry_with_flist_async;
pub use step::EntryStep;

use std::io::{self, Read};
use std::path::Path;

use crate::AmRoot;
use crate::CompatibilityFlags;
use crate::ProtocolVersion;
use crate::acl::{AclCache, receive_acl_cached};
use crate::codec::{ProtocolCodecEnum, create_protocol_codec};
use crate::iconv::{FilenameConverter, FullFname};
use crate::xattr::XattrCache;

use super::entry::FileEntry;
use super::flags::FileFlags;
use super::growth::{FLIST_START_LARGE, FlistGrowth};
use super::intern::PathInterner;
use super::state::{FileListCompressionState, FileListStats};
use super::trace::ProcessRole;
use del_hier::DeletionHierarchy;

pub use flags::FlagsResult;
pub(crate) use metadata::MetadataResult;

/// State maintained while reading a file list from the wire.
///
/// The rsync protocol uses compression across entries, where fields that match
/// the previous entry are omitted. This reader maintains the necessary state
/// to decode these compressed entries.
///
/// # Upstream Reference
///
/// Mirrors the static local state in `flist.c:recv_file_entry()` - the
/// `lastname`, `modtime`, `mode`, `uid`, `gid`, `rdev`, and `rdev_major`
/// variables that persist across calls during `recv_file_list()`.
#[derive(Debug)]
pub struct FileListReader {
    /// Protocol version being used.
    protocol: ProtocolVersion,
    /// Protocol codec for version-aware encoding/decoding.
    codec: ProtocolCodecEnum,
    /// Compatibility flags for this session.
    compat_flags: Option<CompatibilityFlags>,
    /// Compression state for cross-entry field sharing.
    state: FileListCompressionState,
    /// Statistics collected during file list reading.
    stats: FileListStats,
    /// Whether to preserve (and thus read) UID values from the wire.
    preserve_uid: bool,
    /// Whether to preserve (and thus read) GID values from the wire.
    preserve_gid: bool,
    /// Whether to preserve (and thus read) symlink targets from the wire.
    preserve_links: bool,
    /// Whether to preserve (and thus read) device numbers (block/char) from the wire.
    preserve_devices: bool,
    /// Whether to preserve (and thus read) special files (FIFOs/sockets) from the wire.
    preserve_specials: bool,
    /// Whether to preserve (and thus read) hardlink indices from the wire.
    preserve_hard_links: bool,
    /// Whether to preserve (and thus read) access times from the wire.
    preserve_atimes: bool,
    /// Whether to preserve (and thus read) creation times from the wire.
    preserve_crtimes: bool,
    /// Whether `--delete-missing-args` is active (upstream `missing_args == 2`).
    ///
    /// When true, a mode-0 sentinel entry is legitimate and bypasses the
    /// file-mode type-bit validation performed while reading each entry.
    /// upstream: flist.c:recv_file_entry() line 1222 `missing_args != 2`.
    delete_missing_args: bool,
    /// Whether sender is in checksum mode (--checksum / -c).
    always_checksum: bool,
    /// Whether to preserve (and thus read) ACLs from the wire.
    preserve_acls: bool,
    /// Whether to preserve (and thus read) extended attributes from the wire.
    preserve_xattrs: bool,
    /// Xattr preservation level (1 = normal, 2 = include rsync.% internal attrs).
    ///
    /// Only meaningful when `preserve_xattrs` is true. Corresponds to the number
    /// of `-X` flags passed on the command line. Level 2 preserves rsync-internal
    /// attributes like `rsync.%stat` and `rsync.%aacl`.
    xattr_level: u32,
    /// The receiver's upstream `am_root`.
    ///
    /// Decides whether a received non-user xattr name is kept, disguised
    /// under `user.rsync.` or dropped (`xattrs.c:879-887`).
    am_root: AmRoot,
    /// Length of checksum to read (depends on protocol and checksum algorithm).
    flist_csum_len: usize,
    /// Optional filename encoding converter (for --iconv support).
    iconv: Option<FilenameConverter>,
    /// Whether the negotiated session converts symlink TARGETS through iconv.
    ///
    /// Mirrors the sender's `sender_symlink_iconv`: the receiver only runs a
    /// received symlink target through `ic_recv` when `--iconv` is active AND
    /// `CF_SYMLINK_ICONV` was negotiated. Against a proto-30 / pre-3.1 peer the
    /// target arrives as raw local bytes and must NOT be transcoded.
    ///
    /// upstream: flist.c:1550 gates the recv-side conversion on
    /// `sender_symlink_iconv` (compat.c:801-803).
    symlink_iconv: bool,
    /// How `full_fname()` names an entry in a diagnostic.
    full_fname: FullFname,
    /// Whether `--relative` (`-R`) paths are active.
    ///
    /// Controls pathname validation: when false, absolute paths (leading `/`)
    /// are rejected. When true, leading slashes are stripped instead.
    /// upstream: flist.c:1098 `!relative_paths && *thisname == '/'`
    relative_paths: bool,
    /// Whether the transfer is recursive (`-r`).
    ///
    /// Below protocol 30 this decides whether the directories under a top
    /// directory are content directories too. upstream: flist.c:1509
    recurse: bool,
    /// Deletion hierarchy of the entries received below protocol 30.
    del_hier: DeletionHierarchy,
    /// Whether received names pass through the daemon's `sanitize_path()`.
    ///
    /// upstream: flist.c:1103 `if (sanitize_paths) sanitize_path(thisname, ...)`
    sanitize_paths: bool,
    /// Wire NDX start of the current flist segment.
    ///
    /// Used to distinguish abbreviated vs unabbreviated hardlink followers.
    /// Abbreviated followers (leader in same segment, idx >= ndx_start) have
    /// metadata skipped on wire. Unabbreviated followers carry full metadata.
    /// upstream: flist.c:recv_file_entry() line 1134
    ndx_start: i32,
    /// Interner for deduplicating parent directory paths across file entries.
    ///
    /// When many entries share the same parent directory, the interner ensures
    /// they all point to a single `Arc<Path>` allocation instead of each holding
    /// an independent copy.
    dirname_interner: PathInterner,
    /// I/O error bits the PEER reported in the file-list trailer, sanitized
    /// but NOT gated on `--ignore-errors`.
    ///
    /// Upstream keeps this separate from a locally-generated error because the
    /// two obey different rules: `flist.c:3295/3313/3416` accumulate the peer's
    /// value only `if (!ignore_errors)`. The gate belongs to the consumer, which
    /// knows the option; keeping the raw value here lets that decision be made
    /// in exactly one place. See [`Self::peer_io_error`].
    peer_io_error: i32,
    /// I/O error bits this receiver generated while decoding the list.
    ///
    /// Upstream sets these unconditionally - `flist.c:1087`'s filename-transcode
    /// failure has no `ignore_errors` check - so they must NOT be folded in with
    /// the peer's value. See [`Self::local_io_error`].
    local_io_error: i32,
    /// ACL cache for tracking received ACL definitions.
    ///
    /// When `preserve_acls` is enabled, ACL data is read from the wire after
    /// the checksum for each entry. Literal ACL definitions are stored in this
    /// cache and referenced by index. Upstream uses `access_acl_list` and
    /// `default_acl_list` globals - we encapsulate them in `AclCache`.
    acl_cache: AclCache,
    /// Cache of received xattr sets, indexed by position.
    ///
    /// Populated during file list reading when `preserve_xattrs` is true.
    /// Each file entry stores an index into this cache rather than duplicating
    /// the full xattr list. Mirrors upstream rsync's `rsync_xal_l`.
    xattr_cache: XattrCache,
    /// Growth of the list being received, upstream's per-`recv_file_list()`
    /// `flist`. Reset at each end marker, since every sub-list is a new list.
    /// upstream: flist.c:3275-3276
    flist_growth: FlistGrowth,
    /// Growth of the receiver's `dir_flist` under INC_RECURSE. Never reset:
    /// it holds every directory received across all sub-lists.
    /// upstream: flist.c:3278-3282,3342-3344
    dir_flist_growth: FlistGrowth,
    /// Whether the initial list has ended. Upstream reads the initial list in
    /// the pre-fork receiver and every sub-list in the forked receiver, which
    /// is the role `my_alloc()` names in its refusal.
    initial_list_done: bool,
}

impl FileListReader {
    /// Creates a new file list reader for the given protocol version.
    #[must_use]
    pub fn new(protocol: ProtocolVersion) -> Self {
        let codec = create_protocol_codec(protocol.as_u8());

        Self {
            protocol,
            codec,
            compat_flags: None,
            state: FileListCompressionState::new(),
            stats: FileListStats::default(),
            preserve_uid: false,
            preserve_gid: false,
            preserve_links: false,
            preserve_devices: false,
            preserve_specials: false,
            preserve_hard_links: false,
            preserve_atimes: false,
            preserve_crtimes: false,
            delete_missing_args: false,
            always_checksum: false,
            preserve_acls: false,
            preserve_xattrs: false,
            xattr_level: 0,
            am_root: AmRoot::Unprivileged,
            flist_csum_len: 0,
            iconv: None,
            symlink_iconv: false,
            full_fname: FullFname::default(),
            relative_paths: false,
            recurse: false,
            del_hier: DeletionHierarchy::default(),
            sanitize_paths: false,
            ndx_start: 0,
            dirname_interner: PathInterner::new(),
            peer_io_error: 0,
            local_io_error: 0,
            acl_cache: AclCache::new(),
            xattr_cache: XattrCache::new(),
            flist_growth: FlistGrowth::default(),
            dir_flist_growth: FlistGrowth::default(),
            initial_list_done: false,
        }
    }

    /// Creates a new file list reader with compatibility flags.
    #[must_use]
    pub fn with_compat_flags(protocol: ProtocolVersion, compat_flags: CompatibilityFlags) -> Self {
        let codec = create_protocol_codec(protocol.as_u8());

        Self {
            protocol,
            codec,
            compat_flags: Some(compat_flags),
            state: FileListCompressionState::new(),
            stats: FileListStats::default(),
            preserve_uid: false,
            preserve_gid: false,
            preserve_links: false,
            preserve_devices: false,
            preserve_specials: false,
            preserve_hard_links: false,
            preserve_atimes: false,
            preserve_crtimes: false,
            delete_missing_args: false,
            always_checksum: false,
            preserve_acls: false,
            preserve_xattrs: false,
            xattr_level: 0,
            am_root: AmRoot::Unprivileged,
            flist_csum_len: 0,
            iconv: None,
            symlink_iconv: false,
            full_fname: FullFname::default(),
            relative_paths: false,
            recurse: false,
            del_hier: DeletionHierarchy::default(),
            sanitize_paths: false,
            ndx_start: 0,
            dirname_interner: PathInterner::new(),
            peer_io_error: 0,
            local_io_error: 0,
            acl_cache: AclCache::new(),
            xattr_cache: XattrCache::new(),
            flist_growth: FlistGrowth::default(),
            dir_flist_growth: FlistGrowth::default(),
            initial_list_done: false,
        }
    }

    /// Sets whether UID values should be read from the wire.
    #[inline]
    #[must_use]
    pub const fn with_preserve_uid(mut self, preserve: bool) -> Self {
        self.preserve_uid = preserve;
        self
    }

    /// Sets whether GID values should be read from the wire.
    #[inline]
    #[must_use]
    pub const fn with_preserve_gid(mut self, preserve: bool) -> Self {
        self.preserve_gid = preserve;
        self
    }

    /// Sets whether symlink targets should be read from the wire.
    #[inline]
    #[must_use]
    pub const fn with_preserve_links(mut self, preserve: bool) -> Self {
        self.preserve_links = preserve;
        self
    }

    /// Sets whether device numbers (block/char) should be read from the wire.
    #[inline]
    #[must_use]
    pub const fn with_preserve_devices(mut self, preserve: bool) -> Self {
        self.preserve_devices = preserve;
        self
    }

    /// Sets whether special files (FIFOs/sockets) should be read from the wire.
    ///
    /// Upstream `flist.c` checks `preserve_specials` separately from
    /// `preserve_devices` for `IS_SPECIAL()` file types.
    #[inline]
    #[must_use]
    pub const fn with_preserve_specials(mut self, preserve: bool) -> Self {
        self.preserve_specials = preserve;
        self
    }

    /// Sets whether hardlink indices should be read from the wire.
    #[inline]
    #[must_use]
    pub const fn with_preserve_hard_links(mut self, preserve: bool) -> Self {
        self.preserve_hard_links = preserve;
        self
    }

    /// Sets whether access times should be read from the wire.
    #[inline]
    #[must_use]
    pub const fn with_preserve_atimes(mut self, preserve: bool) -> Self {
        self.preserve_atimes = preserve;
        self
    }

    /// Sets whether creation times should be read from the wire.
    #[inline]
    #[must_use]
    pub const fn with_preserve_crtimes(mut self, preserve: bool) -> Self {
        self.preserve_crtimes = preserve;
        self
    }

    /// Sets whether `--delete-missing-args` is active.
    ///
    /// When enabled, a mode-0 sentinel entry (upstream `missing_args == 2`) is
    /// accepted instead of being rejected by the file-mode type-bit validation.
    #[inline]
    #[must_use]
    pub const fn with_delete_missing_args(mut self, enabled: bool) -> Self {
        self.delete_missing_args = enabled;
        self
    }

    /// Sets whether ACLs should be read from the wire.
    ///
    /// When enabled, ACL indices are read after other metadata.
    #[inline]
    #[must_use]
    pub const fn with_preserve_acls(mut self, preserve: bool) -> Self {
        self.preserve_acls = preserve;
        self
    }

    /// Sets whether extended attributes should be read from the wire.
    ///
    /// When enabled, xattr indices are read after ACL indices.
    #[inline]
    #[must_use]
    pub const fn with_preserve_xattrs(mut self, preserve: bool) -> Self {
        self.preserve_xattrs = preserve;
        if preserve && self.xattr_level == 0 {
            self.xattr_level = 1;
        }
        self
    }

    /// Sets the xattr preservation level.
    ///
    /// Level 1 is normal xattr preservation (`-X`). Level 2 also preserves
    /// rsync-internal attributes like `rsync.%stat` (`-XX`).
    #[inline]
    #[must_use]
    pub const fn with_xattr_level(mut self, level: u32) -> Self {
        self.xattr_level = level;
        if level > 0 {
            self.preserve_xattrs = true;
        }
        self
    }

    /// Sets the receiver's upstream `am_root`.
    ///
    /// Decides how a received non-user xattr name is stored.
    #[inline]
    #[must_use]
    pub const fn with_am_root(mut self, am_root: AmRoot) -> Self {
        self.am_root = am_root;
        self
    }

    /// Enables checksum mode (--checksum / -c) with the given checksum length.
    ///
    /// When enabled, checksums are read for regular files. For protocol < 28,
    /// checksums are also read for non-regular files (empty_sum).
    #[inline]
    #[must_use]
    pub const fn with_always_checksum(mut self, csum_len: usize) -> Self {
        self.always_checksum = true;
        self.flist_csum_len = csum_len;
        self
    }

    /// Sets the filename encoding converter for iconv support.
    #[inline]
    #[must_use]
    pub const fn with_iconv(mut self, converter: FilenameConverter) -> Self {
        self.iconv = Some(converter);
        self
    }

    /// Sets whether received symlink TARGETS are transcoded through iconv.
    ///
    /// Must reflect the negotiated `CF_SYMLINK_ICONV` capability AND an active
    /// `--iconv`. When `false`, symlink targets are decoded as raw local bytes
    /// even if a filename converter is attached.
    ///
    /// upstream: flist.c:1550 gates the recv-side conversion on
    /// `sender_symlink_iconv` (compat.c:801-803).
    #[inline]
    #[must_use]
    pub const fn with_symlink_iconv(mut self, symlink_iconv: bool) -> Self {
        self.symlink_iconv = symlink_iconv;
        self
    }

    /// Sets how diagnostics name an entry. Upstream's current directory moves
    /// into the destination between the initial list and the first sub-list, so
    /// the receiver sets this again then (main.c:919 `change_dir()`).
    pub fn set_full_fname(&mut self, full_fname: FullFname) {
        self.full_fname = full_fname;
    }

    /// Sets whether `--relative` (`-R`) transfer mode is active.
    ///
    /// When enabled, leading slashes on received filenames are stripped instead
    /// of causing an abort. When disabled, absolute paths from the sender are
    /// rejected as unsafe.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1098`: `!relative_paths && *thisname == '/'`
    #[inline]
    #[must_use]
    pub const fn with_relative_paths(mut self, relative: bool) -> Self {
        self.relative_paths = relative;
        self
    }

    /// Sets whether the transfer is recursive (`-r`).
    ///
    /// Only protocols below 30 need it: their file list does not say which
    /// directories were sent with their contents. When unset, only the top
    /// directories count as content directories.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1509`: `in_del_hier = recurse`
    #[inline]
    #[must_use]
    pub const fn with_recurse(mut self, recurse: bool) -> Self {
        self.recurse = recurse;
        self
    }

    /// Sets whether received names are sanitized, as on a daemon that serves a
    /// module it is not chrooted to.
    ///
    /// Sanitizing turns an empty name into `.`. After a failed `--iconv`
    /// conversion a directory therefore stands for the transfer root, and
    /// anything else is refused as a forged one.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1103-1104`: `if (sanitize_paths) sanitize_path(...)`
    /// - `util1.c:1357`: `sanitize_path()` returns `.` for an empty path
    #[inline]
    #[must_use]
    pub const fn with_sanitize_paths(mut self, sanitize: bool) -> Self {
        self.sanitize_paths = sanitize;
        self
    }

    /// Returns the statistics collected during file list reading.
    #[must_use]
    pub const fn stats(&self) -> &FileListStats {
        &self.stats
    }

    /// I/O error bits the PEER reported in the file-list trailer.
    ///
    /// Already reduced to `IOERR_VALID_MASK`, but deliberately NOT gated on
    /// `--ignore-errors`: upstream applies that gate at the point of use
    /// (`flist.c:3295`, `:3313`, `:3416` all read
    /// `if (!ignore_errors) io_error |= err & IOERR_VALID_MASK`). Callers that
    /// hold the option must apply it; callers that do not must not use this.
    ///
    /// There is deliberately no combined accessor. The two kinds of error obey
    /// different upstream rules, and a single getter is what let four of five
    /// consumers silently pick the wrong one.
    #[must_use]
    pub const fn peer_io_error(&self) -> i32 {
        self.peer_io_error
    }

    /// I/O error bits generated locally while decoding the list.
    ///
    /// Upstream never gates these on `--ignore-errors` (`flist.c:1087`), so they
    /// apply unconditionally.
    #[must_use]
    pub const fn local_io_error(&self) -> i32 {
        self.local_io_error
    }

    /// Returns a reference to the ACL cache.
    ///
    /// Callers can use this to look up ACL definitions by index after
    /// reading the file list.
    #[must_use]
    pub const fn acl_cache(&self) -> &AclCache {
        &self.acl_cache
    }

    /// Returns a reference to the xattr cache populated during file list reading.
    ///
    /// Each cached entry is an [`XattrList`](crate::xattr::XattrList) containing
    /// the xattr name-value pairs for one or more files. File entries reference
    /// these cached lists by index via [`FileEntry::xattr_ndx`].
    #[must_use]
    pub fn xattr_cache(&self) -> &XattrCache {
        &self.xattr_cache
    }

    /// Whether INC_RECURSE was negotiated for this session.
    fn inc_recurse(&self) -> bool {
        self.compat_flags
            .is_some_and(|flags| flags.contains(CompatibilityFlags::INC_RECURSE))
    }

    /// The role upstream's `who_am_i()` reports while this list is received.
    ///
    /// upstream: rsync.c:1074-1082
    const fn list_role(&self) -> ProcessRole {
        if self.initial_list_done {
            ProcessRole::Receiver
        } else {
            ProcessRole::PreForkReceiver
        }
    }

    /// Creates the list's pointer arrays the first time a list is read from.
    ///
    /// upstream: flist.c:3275-3282 - `flist_expand(flist, FLIST_START_LARGE)`
    /// for every list, and the same for `dir_flist` on the first list under
    /// INC_RECURSE.
    fn start_list_growth(&mut self) -> io::Result<()> {
        let role = self.list_role();
        if !self.flist_growth.is_started() {
            self.flist_growth.expand(FLIST_START_LARGE, role)?;
        }
        if self.inc_recurse() && !self.dir_flist_growth.is_started() {
            self.dir_flist_growth.expand(FLIST_START_LARGE, role)?;
        }
        Ok(())
    }

    /// Ends the current list: the next one is a fresh upstream `flist`.
    fn end_list_growth(&mut self) {
        self.flist_growth = FlistGrowth::default();
        self.initial_list_done = true;
    }

    /// Sets the wire NDX start of the current flist segment.
    ///
    /// Must be called before reading entries in each flist segment so that
    /// abbreviated vs unabbreviated hardlink followers are distinguished
    /// correctly on the wire.
    /// upstream: flist.c:recv_file_entry() uses `flist->ndx_start`
    pub fn set_ndx_start(&mut self, ndx_start: i32) {
        self.ndx_start = ndx_start;
    }

    /// Prepares the reader for a new incremental flist segment.
    ///
    /// Updates ndx_start for the new segment but preserves compression state.
    /// upstream: `recv_file_entry()` uses static variables for name compression,
    /// uid, gid, etc. These statics persist across `recv_file_list()` calls -
    /// sub-list entries can reference names from previous segments via the
    /// `XMIT_SAME_NAME` flag. Only the segment index base changes.
    pub fn reset_for_new_segment(&mut self, ndx_start: i32) {
        self.ndx_start = ndx_start;
    }

    /// Returns true if this is an abbreviated hardlink follower whose metadata
    /// was skipped on the wire (leader is in the same flist segment).
    ///
    /// Unabbreviated followers (leader in a previous flist segment) carry full
    /// metadata on the wire and must NOT skip reading it.
    /// upstream: flist.c:recv_file_entry() line 1134
    #[inline]
    pub(crate) fn is_abbreviated_follower(
        &self,
        flags: FileFlags,
        hardlink_idx: Option<u32>,
    ) -> bool {
        if !flags.hlinked() || flags.hlink_first() {
            return false;
        }
        match hardlink_idx {
            Some(idx) => (idx as i32) >= self.ndx_start,
            None => false,
        }
    }

    /// Reads the next file entry from the stream.
    ///
    /// Wire format order (matching upstream rsync flist.c recv_file_entry):
    /// 1. Flags
    /// 2. Name (with prefix compression)
    /// 3. Hardlink index (if follower) - then STOP for followers
    /// 4. File size
    /// 5. Mtime (if not XMIT_SAME_TIME)
    /// 6. Nsec (if XMIT_MOD_NSEC)
    /// 7. Crtime (if preserving, not XMIT_CRTIME_EQ_MTIME)
    /// 8. Mode (if not XMIT_SAME_MODE)
    /// 9. Atime (if preserving, non-dir, not XMIT_SAME_ATIME)
    /// 10. UID + user name (if preserving, not XMIT_SAME_UID)
    /// 11. GID + group name (if preserving, not XMIT_SAME_GID)
    /// 12. Device numbers (if device/special file)
    /// 13. Symlink target (if symlink)
    ///
    /// Returns `None` when the end-of-list marker is received (a zero byte).
    /// Returns an error on I/O failure or malformed data.
    ///
    /// # Upstream Reference
    ///
    /// See `flist.c:recv_file_entry()` lines 1089-1415 for the complete wire decoding.
    pub fn read_entry<R: Read + ?Sized>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<Option<FileEntry>> {
        self.read_entry_with_flist(reader, &[])
    }

    /// Reads the next file entry, using `segment_entries` to resolve abbreviated
    /// hardlink followers.
    ///
    /// When an abbreviated follower is encountered (leader in the same flist
    /// segment), its metadata is copied from the leader entry and the
    /// compression state is updated to stay in sync with the sender.
    ///
    /// `segment_entries` must contain all entries already read in the current
    /// flist segment (i.e., entries at indices `0..` corresponding to wire
    /// NDXes `ndx_start..`).
    ///
    /// # Upstream Reference
    ///
    /// `flist.c:recv_file_entry()` lines 1134-1171 - receiver copies metadata
    /// from leader and updates static compression variables.
    pub fn read_entry_with_flist<R: Read + ?Sized>(
        &mut self,
        reader: &mut R,
        segment_entries: &[FileEntry],
    ) -> io::Result<Option<FileEntry>> {
        self.start_list_growth()?;
        let flags = match self.read_flags(reader)? {
            FlagsResult::EndOfList => {
                self.end_list_growth();
                return Ok(None);
            }
            FlagsResult::IoError(code) => {
                // upstream: flist.c:3295-3296,3313-3314 recv_file_list() does
                // `if (!ignore_errors) io_error |= err & IOERR_VALID_MASK` and
                // breaks the loop - it does NOT abort the transfer. The mask
                // keeps a hostile peer from planting undefined bits; the
                // `ignore_errors` half of the rule is applied by the consumer,
                // which is the only layer that knows the option.
                self.peer_io_error |= crate::io_error::sanitize_peer_io_error(code);
                self.end_list_growth();
                return Ok(None);
            }
            FlagsResult::Flags(f) => f,
        };
        // upstream: flist.c:3319 - room for the entry is reserved before it
        // is decoded, so a list past --max-alloc is refused at that entry.
        self.flist_growth.push(self.list_role())?;

        let (name, same_len) = self.read_name(reader, flags)?;

        // upstream: flist.c:2504 - sender rejects empty names; we enforce the
        // same invariant as defense-in-depth against a malicious sender.
        if name.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received file entry with zero-length filename",
            ));
        }

        // Hardlink index must come immediately after name on wire.
        // upstream: flist.c:recv_file_entry() "goto create_object" for followers.
        let hardlink_idx = self.read_hardlink_idx(reader, flags, segment_entries.len())?;

        // Abbreviated followers (leader in same flist segment) have metadata
        // copied from the leader; unabbreviated followers carry full metadata.
        // upstream: flist.c:recv_file_entry() lines 1119-1174
        let (size, metadata, link_target, rdev, hardlink_dev_ino, checksum) =
            if self.is_abbreviated_follower(flags, hardlink_idx) {
                // upstream: flist.c:1134-1135 - look up leader in the current segment
                // and copy its metadata. The sender's static compression variables
                // (mode, modtime, uid, gid, atime) were already updated from the
                // leader's data before `goto the_end`, so the receiver must mirror
                // this by updating its compression state from the leader too.
                //
                // `is_abbreviated_follower` returns `false` when `hardlink_idx`
                // is `None`, so reaching this branch with `None` is an internal
                // invariant violation. Pattern-match and return a typed error
                // instead of panicking so a corrupt wire stream cannot abort
                // the process.
                let Some(idx) = hardlink_idx else {
                    debug_assert!(false, "abbreviated follower without hardlink_idx");
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "abbreviated hardlink follower missing hardlink_idx",
                    ));
                };
                let leader_local_idx = (idx as i32 - self.ndx_start) as usize;

                // upstream: flist.c:1122-1128 - a follower whose reference index
                // is beyond the entries received so far (>= ndx_start + used)
                // is a protocol violation. Upstream logs "hard-link reference
                // out of range" and aborts with exit_cleanup(RERR_PROTOCOL).
                // Mirror that abort instead of silently substituting zero
                // metadata, which would desync the remaining decode.
                let Some(leader) = segment_entries.get(leader_local_idx) else {
                    return Err(crate::protocol_violation::protocol_violation(format!(
                        "hard-link reference out of range: {idx} ({})",
                        i64::from(self.ndx_start) + segment_entries.len() as i64
                    )));
                };

                // upstream: flist.c:1135-1172 - copy fields from leader
                let leader_mode = leader.mode();
                let leader_mtime = leader.mtime();
                let leader_uid = leader.uid();
                let leader_gid = leader.gid();
                let leader_atime = leader.atime();

                // Update compression state to match sender's statics
                // upstream: sender updates mode/modtime/uid/gid/atime at
                // flist.c:768-850 BEFORE goto the_end
                self.state.update_mode(leader_mode);
                self.state.update_mtime(leader_mtime);
                if let Some(uid) = leader_uid {
                    self.state.update_uid(uid);
                }
                if let Some(gid) = leader_gid {
                    self.state.update_gid(gid);
                }
                if (leader_mode & 0o170000) != 0o040000 {
                    self.state.update_atime(leader_atime);
                }
                // upstream: flist.c:1152-1155 - a device follower also carries
                // the leader's rdev_major into the static.
                let leader_type = leader_mode & 0o170000;
                if self.preserve_devices
                    && (leader_type == 0o060000 || leader_type == 0o020000)
                    && let Some(major) = leader.rdev_major()
                {
                    self.state.update_rdev_major(major);
                }

                (
                    leader.size(),
                    MetadataResult {
                        mtime: leader_mtime,
                        nsec: leader.mtime_nsec(),
                        mode: leader_mode,
                        uid: leader_uid,
                        gid: leader_gid,
                        user_name: None,
                        group_name: None,
                        atime: if leader_atime != 0 {
                            Some(leader_atime)
                        } else {
                            None
                        },
                        atime_nsec: leader.atime_nsec(),
                        crtime: None,
                        content_dir: (leader_mode & 0o170000) == 0o040000,
                    },
                    // upstream: flist.c:1540-1542 - the follower copies the
                    // target only. A leader whose target could not be converted
                    // loses its name, the follower does not: it is an entry with
                    // no target, not one marked by an empty target.
                    leader
                        .link_target()
                        .filter(|target| !target.as_os_str().is_empty())
                        .cloned(),
                    leader.rdev_major().zip(leader.rdev_minor()),
                    None,
                    leader.checksum().map(<[u8]>::to_vec),
                )
            } else {
                let size = self.read_size(reader)?;
                let metadata = self.read_metadata(reader, flags)?;
                let rdev = self.read_rdev(reader, metadata.mode, flags)?;
                let link_target = self.read_symlink_target(reader, metadata.mode, &name)?;
                let hardlink_dev_ino = self.read_hardlink_dev_ino(reader, flags, metadata.mode)?;
                let checksum = self.read_checksum(reader, metadata.mode)?;

                (
                    size,
                    metadata,
                    link_target,
                    rdev,
                    hardlink_dev_ino,
                    checksum,
                )
            };

        // upstream: flist.c recv_file_entry() iconv_buf(ic_recv, ...)
        // Decode the wire-charset filename bytes to local-charset bytes via
        // the configured FilenameConverter. With no converter (default), this
        // is a no-op; the prefix-compression buffer continues to hold the
        // unconverted wire bytes so subsequent entries share the prefix as the
        // sender intended (mirrors upstream's `lastname` semantics).
        let converted_name = self.apply_encoding_conversion(name)?;

        // upstream: flist.c:1097-1101 - clean_fname(CFN_REFUSE_DOT_DOT_DIRS)
        // then reject leading '/' when !relative_paths.
        // In --relative mode, leading slashes are stripped instead.
        //
        // upstream: flist.c:3408-3411, flist.c:3754-3766 - the receiver sorts
        // a `--relative` name with its leading slash and strips it afterwards.
        // The name is stored stripped, so no path is ever built from a rooted
        // one, and the slash is kept as a bit for the sort to honour.
        let rooted = self.relative_paths && converted_name.first() == Some(&b'/');
        let mut cleaned_name = self.clean_and_validate_name(converted_name)?;
        // upstream: flist.c:1103-1104 - sanitize_path() returns "." for "".
        if self.sanitize_paths && cleaned_name.is_empty() {
            cleaned_name.push(b'.');
        }

        // upstream: flist.c:1375-1382 recv_file_entry() -
        //   /* "." is the synthetic transfer root.  Reinterpreting it as a file
        //    * lets --force recursively remove the real destination directory
        //    * before the receiver creates that file. */
        //   if ((!strcmp(thisname, ".") || !strcmp(thisname, "/.")) && !S_ISDIR(mode)) {
        //           rprintf(FERROR, "ERROR: rejecting non-directory transfer-root entry: %s\n", thisname);
        //           exit_cleanup(RERR_PROTOCOL);
        //   }
        //
        // The receiver exempts the synthetic `.` root from its requested-name
        // filter, so a malicious sender that encodes `.` with regular-file mode
        // gets an unfiltered entry whose destination path IS the transfer root.
        // Every make-way site then sees a directory standing where a regular
        // file must be written and, under `--force`/`--delete`, clears it
        // recursively - erasing receiver-owned files that were never part of
        // the requested transfer. `--delete` is not needed for the attack.
        //
        // A directory is the only legitimate encoding of this name, so the
        // guard is a type check, not a scope narrowing: it must NOT be spelled
        // as an exception inside the obstacle-removal path, because upstream
        // keeps `del_opts` unconditional there and rejects the entry at the
        // point of decode instead - which also protects every other consumer of
        // the name (mkdir, rename, backup) from the same forgery.
        //
        // Checked on the CLEANED name, matching upstream: `thisname` at
        // flist.c:1378 has already been through clean_fname() at :1097-1098.
        // Both upstream spellings are honoured - `/.` survives cleaning in
        // `--relative` mode, where leading slashes are stripped rather than
        // refused.
        if matches!(cleaned_name.as_slice(), b"." | b"/.")
            && !matches!(
                crate::flist::FileType::from_mode(metadata.mode),
                Some(crate::flist::FileType::Directory)
            )
        {
            // upstream: flist.c:1381 exit_cleanup(RERR_PROTOCOL) (exit 2).
            return Err(crate::protocol_violation::protocol_violation(format!(
                "ERROR: rejecting non-directory transfer-root entry: {}",
                String::from_utf8_lossy(&cleaned_name)
            )));
        }

        // Construct entry from raw bytes (avoids UTF-8 validation on Unix)
        let mut entry = FileEntry::from_raw_bytes(
            cleaned_name,
            size,
            metadata.mode,
            metadata.mtime,
            metadata.nsec,
            flags,
        );
        entry.set_rooted(rooted);

        // upstream: flist.c:1423-1432 - FLAG_HLINKED is recorded only when
        // preserve_hard_links is on, and generator.c:2383 re-checks the
        // option before every F_HLINK_NOT_FIRST use. Without -H a raw
        // XMIT_HLINKED wire bit must not survive the decode: keeping it
        // would classify the entry as a hardlink "follower" the receiver
        // drops from the transfer set and never links - a silent omission
        // at exit 0. Only the interpretation is gated here; the bytes
        // consumed above are unchanged.
        if !self.preserve_hard_links {
            entry.set_hlinked(false);
            entry.set_hlink_first(false);
        }

        // Intern the dirname so entries in the same directory share
        // a single Arc<Path> allocation instead of each holding a separate copy.
        // This mirrors upstream rsync's shared dirname pointer pool.
        let parent = entry.path().parent().filter(|p| !p.as_os_str().is_empty());
        let interned_dirname = match parent {
            Some(p) => self.dirname_interner.intern(p),
            None => self.dirname_interner.intern(Path::new("")),
        };
        entry.set_dirname(interned_dirname);

        if let Some(target) = link_target {
            entry.set_link_target(target);
        }
        if let Some((major, minor)) = rdev {
            entry.set_rdev(major, minor);
        }
        if let Some(idx) = hardlink_idx {
            entry.set_hardlink_idx(idx);
        }
        if let Some(uid) = metadata.uid {
            entry.set_uid(uid);
        }
        if let Some(gid) = metadata.gid {
            entry.set_gid(gid);
        }
        if let Some(name) = metadata.user_name {
            entry.set_user_name(name);
        }
        if let Some(name) = metadata.group_name {
            entry.set_group_name(name);
        }
        if let Some(atime) = metadata.atime {
            entry.set_atime(atime);
            entry.set_atime_nsec(metadata.atime_nsec);
        }
        if let Some(crtime) = metadata.crtime {
            entry.set_crtime(crtime);
        }
        if entry.is_dir() {
            let content_dir = if self.protocol.as_u8() >= 30 {
                metadata.content_dir
            } else {
                let is_transfer_root = entry.path().as_os_str() == ".";
                self.pre30_content_dir(flags.top_dir(), is_transfer_root, same_len)
            };
            entry.set_content_dir(content_dir);
        }
        if let Some((dev, ino)) = hardlink_dev_ino {
            entry.set_hardlink_dev(dev);
            entry.set_hardlink_ino(ino);
        }
        if let Some(sum) = checksum {
            entry.set_checksum(sum);
        }

        // Read ACLs from the wire (after checksum, before xattrs).
        // upstream: flist.c:1634-1637 - ACLs are read for all non-symlink entries,
        // including abbreviated hardlink followers. Symlinks never carry ACLs.
        if self.preserve_acls && !entry.is_symlink() {
            let (access_ndx, def_ndx) =
                receive_acl_cached(reader, entry.is_dir(), &mut self.acl_cache)?;
            entry.set_acl_ndx(access_ndx);
            if let Some(ndx) = def_ndx {
                entry.set_def_acl_ndx(ndx);
            }
        }

        // Read xattr index/data from wire (after ACLs).
        // upstream: flist.c:1634-1637 - receive_xattr() is called after
        // receive_acl() and runs for ALL entries including hardlink followers.
        if self.preserve_xattrs {
            let xattr_ndx =
                self.xattr_cache
                    .receive_xattr(reader, self.am_root, self.xattr_level)?;
            entry.set_xattr_ndx(xattr_ndx);
        }

        // upstream: flist.c:3342-3344 - under INC_RECURSE each received
        // directory is also appended to dir_flist.
        if entry.is_dir() && self.inc_recurse() {
            self.dir_flist_growth.push(self.list_role())?;
        }
        self.update_stats(&entry);

        // upstream: flist.c:3358-3360 - recv_file_list() prints `recv_file_name(%s)`
        // for each entry as its loop stores it. Every oc receive loop decodes
        // through here, so this is the one owner for that emission.
        super::trace::trace_recv_file_name(entry.name());

        Ok(Some(entry))
    }
}

/// Convenience function for reading individual entries without maintaining
/// reader state. For reading multiple entries, use [`FileListReader`] to
/// benefit from cross-entry compression.
///
/// Returns `Ok(Some(entry))` on success, `Ok(None)` at end-of-list, or
/// `Err` on I/O or protocol error.
///
/// # Upstream Reference
///
/// See `flist.c:recv_file_entry()` for the canonical wire format decoding.
pub fn read_file_entry<R: Read>(
    reader: &mut R,
    protocol: ProtocolVersion,
) -> io::Result<Option<FileEntry>> {
    let mut list_reader = FileListReader::new(protocol);
    list_reader.read_entry(reader)
}
