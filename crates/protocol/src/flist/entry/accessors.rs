use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use super::super::wire_path::path_bytes_to_wire;
use super::FileEntry;
use super::core::{PRESENT_HLINK_FIRST, PRESENT_HLINKED, PRESENT_TOP_DIR, extract_dirname};
use super::extras::FileEntryExtras;
use super::file_type::FileType;

impl FileEntry {
    /// Returns a mutable reference to the extras, allocating if needed.
    #[inline]
    pub(super) fn extras_mut(&mut self) -> &mut FileEntryExtras {
        self.extras
            .get_or_insert_with(|| Box::new(FileEntryExtras::default()))
    }

    /// Returns the relative path name of the entry.
    #[must_use]
    pub fn name(&self) -> &str {
        self.name.to_str().unwrap_or("")
    }

    /// Returns the relative path of the entry.
    #[must_use]
    pub const fn path(&self) -> &PathBuf {
        &self.name
    }

    /// Returns the interned parent directory path.
    ///
    /// When the entry was built through [`super::super::read::FileListReader`]
    /// with interning enabled, this `Arc<Path>` is shared with other entries in
    /// the same directory, avoiding redundant heap allocations.
    ///
    /// For root-level entries (no directory separator in the name), returns
    /// an `Arc` pointing to the empty path `""`.
    #[inline]
    #[must_use]
    pub fn dirname(&self) -> &Arc<Path> {
        &self.dirname
    }

    /// Prepends a parent directory prefix to this entry's path.
    ///
    /// Used when receiving incremental file list segments (INC_RECURSE) where
    /// entries arrive with paths relative to their parent directory. This
    /// reconstructs the full relative path by joining the parent prefix.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:recv_file_list()` - entries in sub-lists use basename-only paths
    /// - `flist.c:f_name()` - reconstructs full path by prepending `dirname`
    pub fn prepend_dir(&mut self, parent: &Path) {
        self.name = parent.join(&self.name);
        self.dirname = extract_dirname(&self.name);
        self.forget_wire_name();
    }

    /// Replaces the relative path name of the entry.
    ///
    /// Used by the receiver's single-file rename path (upstream
    /// `main.c:get_local_name()`): when the daemon resolves a
    /// `module/tail` destination to a non-directory leaf, the receiver
    /// rewrites the lone flist entry's basename to match the requested
    /// destination basename so that `dest_dir.join(entry.path())` lands
    /// on the operand-named file instead of `dest/legit.txt/legit.txt`.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:872` - `get_local_name()` returns `cp + 1` (the
    ///   basename of `dest_path`) as `local_name`; receiver.c then uses
    ///   `local_name ? local_name : f_name(file)` to compute the on-disk
    ///   path.
    pub fn set_name(&mut self, name: PathBuf) {
        self.name = name;
        self.dirname = extract_dirname(&self.name);
        self.forget_wire_name();
    }

    /// Drops the received-bytes copy once the name no longer is the one read
    /// from the wire. Only non-Unix targets keep one.
    #[inline]
    fn forget_wire_name(&mut self) {
        #[cfg(not(unix))]
        if let Some(extras) = self.extras.as_mut() {
            extras.wire_name = None;
        }
    }

    /// Replaces the dirname with an interned `Arc<Path>`.
    ///
    /// Called by [`super::super::read::FileListReader`] after constructing the
    /// entry to replace the per-entry dirname allocation with a shared reference
    /// from [`super::super::intern::PathInterner`].
    #[inline]
    pub fn set_dirname(&mut self, dirname: Arc<Path>) {
        self.dirname = dirname;
    }

    /// Strips leading `/` characters from the entry path.
    ///
    /// With `--relative`, upstream sends paths with a leading slash (e.g.
    /// `/src/lib/foo.rs`). After sorting, the receiver strips these so that
    /// `dest_dir.join(path)` produces the correct destination.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3651-3667`: `if (strip_root)` block in `flist_sort_and_clean()`
    pub fn strip_leading_slashes(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bytes = self.name.as_os_str().as_bytes();
            let trimmed = bytes.iter().position(|&b| b != b'/').unwrap_or(bytes.len());
            if trimmed > 0 {
                let new_bytes = &bytes[trimmed..];
                if new_bytes.is_empty() {
                    self.name = PathBuf::from(".");
                } else {
                    use std::ffi::OsStr;
                    self.name = PathBuf::from(OsStr::from_bytes(new_bytes));
                }
                self.dirname = extract_dirname(&self.name);
            }
        }
        #[cfg(not(unix))]
        {
            let s = self.name.to_string_lossy();
            // Trim both POSIX `/` and native `\` so behaviour matches the
            // Unix branch when paths arrive in either form (e.g.
            // `\\share\foo` from a Windows operand). Wire-form paths
            // always use `/`, but Windows operands may carry `\`.
            let trimmed = s.trim_start_matches(['/', '\\']);
            if trimmed.len() != s.len() {
                self.name = if trimmed.is_empty() {
                    PathBuf::from(".")
                } else {
                    PathBuf::from(trimmed)
                };
                self.dirname = extract_dirname(&self.name);
            }
            // The received bytes take the Unix arm's trim: wire names use `/`.
            if let Some(extras) = self.extras.as_mut()
                && let Some(raw) = extras.wire_name.as_mut()
            {
                let start = raw.iter().position(|&b| b != b'/').unwrap_or(raw.len());
                if start == raw.len() {
                    extras.wire_name = None;
                } else if start > 0 {
                    *raw = raw[start..].into();
                }
            }
        }
    }

    /// Returns the path as wire-format bytes (rsync filename encoding).
    ///
    /// Used for sorting, comparison, and wire encoding. On Unix, paths are
    /// already `/`-separated and the underlying `OsStr` bytes are returned
    /// without copying (`Cow::Borrowed`). On Windows, native `\` separators
    /// are translated to `/` to match the rsync wire-format invariant
    /// (upstream `flist.c:send_file_entry()` writes filename bytes
    /// verbatim, and upstream's only Windows port runs under Cygwin which
    /// presents `/`-separated paths). When the input already contains no
    /// `\` byte, the borrow path is taken without allocation.
    ///
    /// A received name the local path cannot hold (see [`Self::wire_name`])
    /// is returned as received: both sides number the files in the sorted
    /// order of these bytes.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:854-890` `send_file_entry()` filename emission.
    /// - `util1.c:1146-1152` `clean_fname()` - upstream's only `__CYGWIN__`
    ///   path code; upstream never translates `\`.
    #[inline]
    #[must_use]
    pub fn name_bytes(&self) -> Cow<'_, [u8]> {
        #[cfg(not(unix))]
        if let Some(received) = self
            .extras
            .as_ref()
            .and_then(|extras| extras.wire_name.as_deref())
        {
            return Cow::Borrowed(received);
        }
        path_bytes_to_wire(&self.name)
    }

    /// Returns the name exactly as it was read from the wire: the bytes the
    /// receiver's server-filter and implied-include checks test.
    ///
    /// Never folded or converted, on every platform, and always borrowed. On
    /// Unix these are the name's own bytes. On other targets a valid-UTF-8
    /// name's encoded bytes are the received bytes; a name that is not valid
    /// UTF-8 is stored lossily, and one with a colon under another name on
    /// Windows, so the received bytes are kept beside it and returned here. A
    /// name rewritten after it was read (`set_name`,
    /// `prepend_dir`) returns its new bytes. Unlike [`Self::name_bytes`],
    /// no `\` is translated to `/`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1368-1374` `recv_file_entry()` - `check_server_filter()` and
    ///   the implied-include `check_filter()` both run on the raw `thisname`.
    #[inline]
    #[must_use]
    pub fn wire_name(&self) -> &[u8] {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            self.name.as_os_str().as_bytes()
        }
        #[cfg(not(unix))]
        {
            self.extras
                .as_ref()
                .and_then(|extras| extras.wire_name.as_deref())
                .unwrap_or_else(|| self.name.as_os_str().as_encoded_bytes())
        }
    }

    /// Returns the file size in bytes.
    #[inline]
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Sets the file size in bytes.
    #[inline]
    pub fn set_size(&mut self, size: u64) {
        self.size = size;
    }

    /// Returns the Unix mode bits (type + permissions) as `u32`.
    ///
    /// Internally stored as `u16` (matching upstream rsync's `uint16 mode`,
    /// rsync.h:848). Widened to `u32` on return for API compatibility.
    #[inline]
    #[must_use]
    pub const fn mode(&self) -> u32 {
        self.mode as u32
    }

    /// Sets the Unix mode bits (type + permissions).
    ///
    /// Truncates to 16 bits - only the lower 16 bits carry meaning in POSIX
    /// mode values (4-bit type mask + 12-bit permissions).
    ///
    /// Used to create mode-0 sentinel entries for `--delete-missing-args`,
    /// where the receiver interprets `mode == 0` as a deletion signal.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2951-2955` - a zeroed `st` (mode 0) is sent as the delete-missing-args sentinel
    #[inline]
    pub fn set_mode(&mut self, mode: u32) {
        self.mode = mode as u16;
    }

    /// Returns the permission bits only (without type).
    #[inline]
    #[must_use]
    pub const fn permissions(&self) -> u32 {
        (self.mode as u32) & 0o7777
    }

    /// Returns the file type.
    #[must_use]
    pub fn file_type(&self) -> FileType {
        FileType::from_mode(u32::from(self.mode)).unwrap_or(FileType::Regular)
    }

    /// Returns the modification time as seconds since Unix epoch.
    #[inline]
    #[must_use]
    pub const fn mtime(&self) -> i64 {
        self.mtime
    }

    /// Returns the modification time nanoseconds.
    #[inline]
    #[must_use]
    pub const fn mtime_nsec(&self) -> u32 {
        self.mtime_nsec
    }

    /// Returns the user ID if set.
    #[inline]
    pub const fn uid(&self) -> Option<u32> {
        if self.present & super::core::PRESENT_UID != 0 {
            Some(self.uid)
        } else {
            None
        }
    }

    /// Returns the group ID if set.
    #[inline]
    pub const fn gid(&self) -> Option<u32> {
        if self.present & super::core::PRESENT_GID != 0 {
            Some(self.gid)
        } else {
            None
        }
    }

    /// Returns the symlink target if this is a symlink.
    pub fn link_target(&self) -> Option<&PathBuf> {
        self.extras.as_ref().and_then(|e| e.link_target.as_ref())
    }

    /// Returns the device major number if this is a device.
    pub fn rdev_major(&self) -> Option<u32> {
        self.extras.as_ref().and_then(|e| {
            if e.present & super::extras::EXTRAS_PRESENT_RDEV != 0 {
                Some(e.rdev_major)
            } else {
                None
            }
        })
    }

    /// Returns the device minor number if this is a device.
    pub fn rdev_minor(&self) -> Option<u32> {
        self.extras.as_ref().and_then(|e| {
            if e.present & super::extras::EXTRAS_PRESENT_RDEV != 0 {
                Some(e.rdev_minor)
            } else {
                None
            }
        })
    }

    /// Returns true if this is a top-level directory in the transfer.
    ///
    /// Corresponds to upstream's `FLAG_TOP_DIR`. Used to scope `--delete`
    /// to top-level directories. Stored in the `present` bitfield rather
    /// than a separate `FileFlags` struct.
    #[inline]
    #[must_use]
    pub const fn top_dir(&self) -> bool {
        self.present & PRESENT_TOP_DIR != 0
    }

    /// Sets or clears the top-directory flag.
    #[inline]
    pub fn set_top_dir(&mut self, top: bool) {
        if top {
            self.present |= PRESENT_TOP_DIR;
        } else {
            self.present &= !PRESENT_TOP_DIR;
        }
    }

    /// Returns true if this entry has hardlink information.
    ///
    /// Corresponds to upstream's `FLAG_HLINKED`. Indicates the entry belongs
    /// to a hardlink group. Stored in the `present` bitfield.
    #[inline]
    #[must_use]
    pub const fn hlinked(&self) -> bool {
        self.present & PRESENT_HLINKED != 0
    }

    /// Sets or clears the hardlink flag.
    ///
    /// Called by `normalize_pre30_hardlinks()` and `match_hard_links()` to
    /// mark entries that belong to a hardlink group.
    #[inline]
    pub fn set_hlinked(&mut self, linked: bool) {
        if linked {
            self.present |= PRESENT_HLINKED;
        } else {
            self.present &= !PRESENT_HLINKED;
        }
    }

    /// Returns true if this is the first (leader) entry in a hardlink group.
    ///
    /// Corresponds to upstream's `FLAG_HLINK_FIRST`. Only meaningful when
    /// `hlinked()` is also true.
    #[inline]
    #[must_use]
    pub const fn hlink_first(&self) -> bool {
        self.present & PRESENT_HLINK_FIRST != 0
    }

    /// Sets or clears the hardlink-first flag.
    ///
    /// Called by `match_hard_links()` after sorting to reassign
    /// leader/follower status based on sorted order rather than wire order.
    /// upstream: hlink.c:match_hard_links() reassigns FLAG_HLINK_FIRST.
    #[inline]
    pub fn set_hlink_first(&mut self, first: bool) {
        if first {
            self.present |= PRESENT_HLINK_FIRST;
        } else {
            self.present &= !PRESENT_HLINK_FIRST;
        }
    }

    /// Returns true if this entry is a directory.
    #[inline]
    #[must_use]
    pub const fn is_dir(&self) -> bool {
        self.mode as u32 & 0o170000 == 0o040000 // S_IFDIR
    }

    /// Returns true if this entry is a regular file.
    #[inline]
    #[must_use]
    pub const fn is_file(&self) -> bool {
        self.mode as u32 & 0o170000 == 0o100000 // S_IFREG
    }

    /// Returns true if this entry is a symbolic link.
    #[inline]
    #[must_use]
    pub const fn is_symlink(&self) -> bool {
        self.mode as u32 & 0o170000 == 0o120000 // S_IFLNK
    }

    /// Sets the modification time.
    pub const fn set_mtime(&mut self, secs: i64, nsec: u32) {
        self.mtime = secs;
        self.mtime_nsec = nsec;
    }

    /// Sets the user ID.
    pub const fn set_uid(&mut self, uid: u32) {
        self.uid = uid;
        self.present |= super::core::PRESENT_UID;
    }

    /// Sets the group ID.
    pub const fn set_gid(&mut self, gid: u32) {
        self.gid = gid;
        self.present |= super::core::PRESENT_GID;
    }

    /// Returns the user name if set.
    pub fn user_name(&self) -> Option<&str> {
        self.extras.as_ref().and_then(|e| e.user_name.as_deref())
    }

    /// Sets the user name for cross-system ownership mapping.
    pub fn set_user_name(&mut self, name: String) {
        self.extras_mut().user_name = Some(name);
    }

    /// Drops the user name once the receiver has mapped the uid with it.
    pub fn clear_user_name(&mut self) {
        if let Some(extras) = self.extras.as_mut() {
            extras.user_name = None;
        }
    }

    /// Returns the group name if set.
    pub fn group_name(&self) -> Option<&str> {
        self.extras.as_ref().and_then(|e| e.group_name.as_deref())
    }

    /// Sets the group name for cross-system ownership mapping.
    pub fn set_group_name(&mut self, name: String) {
        self.extras_mut().group_name = Some(name);
    }

    /// Drops the group name once the receiver has mapped the gid with it.
    pub fn clear_group_name(&mut self) {
        if let Some(extras) = self.extras.as_mut() {
            extras.group_name = None;
        }
    }

    /// Sets the symlink target.
    pub fn set_link_target(&mut self, target: PathBuf) {
        self.extras_mut().link_target = Some(target);
    }

    /// Sets the device numbers.
    pub fn set_rdev(&mut self, major: u32, minor: u32) {
        let e = self.extras_mut();
        e.rdev_major = major;
        e.rdev_minor = minor;
        e.present |= super::extras::EXTRAS_PRESENT_RDEV;
    }

    /// Returns the hardlink index if this entry is a hardlink.
    pub fn hardlink_idx(&self) -> Option<u32> {
        self.extras.as_ref().and_then(|e| {
            if e.present & super::extras::EXTRAS_PRESENT_HARDLINK_IDX != 0 {
                Some(e.hardlink_idx)
            } else {
                None
            }
        })
    }

    /// Sets the hardlink index for this entry.
    pub fn set_hardlink_idx(&mut self, idx: u32) {
        let e = self.extras_mut();
        e.hardlink_idx = idx;
        e.present |= super::extras::EXTRAS_PRESENT_HARDLINK_IDX;
    }

    /// Returns the access time as seconds since Unix epoch.
    #[inline]
    #[must_use]
    pub fn atime(&self) -> i64 {
        self.extras.as_ref().map_or(0, |e| e.atime)
    }

    /// Sets the access time (seconds only, nanoseconds unchanged).
    pub fn set_atime(&mut self, secs: i64) {
        self.extras_mut().atime = secs;
    }

    /// Returns the access time nanoseconds.
    #[inline]
    #[must_use]
    pub fn atime_nsec(&self) -> u32 {
        self.extras.as_ref().map_or(0, |e| e.atime_nsec)
    }

    /// Sets the access time nanoseconds.
    pub fn set_atime_nsec(&mut self, nsec: u32) {
        self.extras_mut().atime_nsec = nsec;
    }

    /// Returns the creation time as seconds since Unix epoch.
    #[inline]
    #[must_use]
    pub fn crtime(&self) -> i64 {
        self.extras.as_ref().map_or(0, |e| e.crtime)
    }

    /// Sets the creation time.
    pub fn set_crtime(&mut self, secs: i64) {
        self.extras_mut().crtime = secs;
    }

    /// Returns whether this directory has content to transfer.
    ///
    /// Only meaningful for directories. Returns true for non-directories.
    #[inline]
    #[must_use]
    pub const fn content_dir(&self) -> bool {
        self.present & super::core::PRESENT_CONTENT_DIR != 0
    }

    /// Sets whether this directory has content to transfer.
    ///
    /// When false, XMIT_NO_CONTENT_DIR flag is set on wire.
    pub const fn set_content_dir(&mut self, has_content: bool) {
        if has_content {
            self.present |= super::core::PRESENT_CONTENT_DIR;
        } else {
            self.present &= !super::core::PRESENT_CONTENT_DIR;
        }
    }

    /// Returns whether this directory is a sender-side duplicate.
    ///
    /// Set on a later same-named directory the sender keeps alive under
    /// INC_RECURSE. Internal to the file-list build; never encoded on the wire.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3618` - `file->flags |= FLAG_DUPLICATE` (am_sender branch).
    #[inline]
    #[must_use]
    pub const fn duplicate(&self) -> bool {
        self.present & super::core::PRESENT_DUPLICATE != 0
    }

    /// Marks (or clears) this directory as a sender-side duplicate.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3618` - `file->flags |= FLAG_DUPLICATE` (am_sender branch).
    pub const fn set_duplicate(&mut self, dup: bool) {
        if dup {
            self.present |= super::core::PRESENT_DUPLICATE;
        } else {
            self.present &= !super::core::PRESENT_DUPLICATE;
        }
    }

    /// Returns `true` when the entry's name is sent with a leading `/`.
    ///
    /// Set for the names of an absolute `--relative` operand. [`Self::path`]
    /// never carries the slash; the file-list writer sends it, the sort
    /// honours it and a sender prints it.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2887-2888` - `fn = fbuf`: the whole operand is the name.
    /// - `flist.c:3070` - the sender sorts without stripping the root.
    #[inline]
    #[must_use]
    pub const fn is_rooted(&self) -> bool {
        self.present & super::core::PRESENT_ROOTED != 0
    }

    /// Marks (or clears) the leading `/` of the entry's name.
    ///
    /// A receiver clears it once its list is sorted, which is upstream's
    /// `strip_root` pass.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3662-3674` - `flist_sort_and_clean()` strips the leading
    ///   slashes after the sort.
    pub const fn set_rooted(&mut self, rooted: bool) {
        if rooted {
            self.present |= super::core::PRESENT_ROOTED;
        } else {
            self.present &= !super::core::PRESENT_ROOTED;
        }
    }

    /// Returns the hardlink device number (for protocol < 30).
    #[inline]
    pub fn hardlink_dev(&self) -> Option<i64> {
        self.extras.as_ref().and_then(|e| {
            if e.present & super::extras::EXTRAS_PRESENT_HARDLINK_DEV != 0 {
                Some(e.hardlink_dev)
            } else {
                None
            }
        })
    }

    /// Sets the hardlink device number (for protocol < 30).
    pub fn set_hardlink_dev(&mut self, dev: i64) {
        let e = self.extras_mut();
        e.hardlink_dev = dev;
        e.present |= super::extras::EXTRAS_PRESENT_HARDLINK_DEV;
    }

    /// Returns the hardlink inode number (for protocol < 30).
    #[inline]
    pub fn hardlink_ino(&self) -> Option<i64> {
        self.extras.as_ref().and_then(|e| {
            if e.present & super::extras::EXTRAS_PRESENT_HARDLINK_DEV != 0 {
                Some(e.hardlink_ino)
            } else {
                None
            }
        })
    }

    /// Sets the hardlink inode number (for protocol < 30).
    pub fn set_hardlink_ino(&mut self, ino: i64) {
        let e = self.extras_mut();
        e.hardlink_ino = ino;
        e.present |= super::extras::EXTRAS_PRESENT_HARDLINK_DEV;
    }

    /// Returns the file checksum if set (for --checksum mode).
    #[inline]
    pub fn checksum(&self) -> Option<&[u8]> {
        self.extras.as_ref().and_then(|e| e.checksum.as_deref())
    }

    /// Sets the file checksum (for --checksum mode).
    pub fn set_checksum(&mut self, sum: Vec<u8>) {
        self.extras_mut().checksum = Some(sum);
    }

    /// Returns the access ACL index if set (for --acls mode).
    #[inline]
    pub fn acl_ndx(&self) -> Option<u32> {
        self.extras.as_ref().and_then(|e| {
            if e.present & super::extras::EXTRAS_PRESENT_ACL_NDX != 0 {
                Some(e.acl_ndx)
            } else {
                None
            }
        })
    }

    /// Sets the access ACL index (for --acls mode).
    pub fn set_acl_ndx(&mut self, ndx: u32) {
        let e = self.extras_mut();
        e.acl_ndx = ndx;
        e.present |= super::extras::EXTRAS_PRESENT_ACL_NDX;
    }

    /// Returns the default ACL index if set (for directories in --acls mode).
    ///
    /// Corresponds to upstream's `F_DIR_DEFACL`. Only meaningful for directories.
    #[inline]
    pub fn def_acl_ndx(&self) -> Option<u32> {
        self.extras.as_ref().and_then(|e| {
            if e.present & super::extras::EXTRAS_PRESENT_DEF_ACL_NDX != 0 {
                Some(e.def_acl_ndx)
            } else {
                None
            }
        })
    }

    /// Sets the default ACL index (for directories in --acls mode).
    ///
    /// Corresponds to upstream's `F_DIR_DEFACL`. Only meaningful for directories.
    pub fn set_def_acl_ndx(&mut self, ndx: u32) {
        let e = self.extras_mut();
        e.def_acl_ndx = ndx;
        e.present |= super::extras::EXTRAS_PRESENT_DEF_ACL_NDX;
    }

    /// Returns the extended attribute index if set (for --xattrs mode).
    #[inline]
    pub fn xattr_ndx(&self) -> Option<u32> {
        self.extras.as_ref().and_then(|e| {
            if e.present & super::extras::EXTRAS_PRESENT_XATTR_NDX != 0 {
                Some(e.xattr_ndx)
            } else {
                None
            }
        })
    }

    /// Sets the extended attribute index (for --xattrs mode).
    pub fn set_xattr_ndx(&mut self, ndx: u32) {
        let e = self.extras_mut();
        e.xattr_ndx = ndx;
        e.present |= super::extras::EXTRAS_PRESENT_XATTR_NDX;
    }

    /// Returns the sender-side xattr list if set (for --xattrs mode).
    ///
    /// Populated by the generator from filesystem xattr data.
    /// Names are in wire format.
    #[inline]
    pub fn xattr_list(&self) -> Option<&crate::xattr::XattrList> {
        self.extras.as_ref().and_then(|e| e.xattr_list.as_ref())
    }

    /// Sets the sender-side xattr list (for --xattrs mode).
    ///
    /// The list should contain entries with wire-format names
    /// (translated via `local_to_wire()`).
    pub fn set_xattr_list(&mut self, list: crate::xattr::XattrList) {
        self.extras_mut().xattr_list = Some(list);
    }
    /// Returns the sender's table slot for the ACLs it read for this entry
    /// (the access ACL and, for a directory, the default ACL). `None` when
    /// they are the ones its mode implies.
    #[inline]
    #[must_use]
    pub fn sender_acl_slot(&self) -> Option<u32> {
        self.extras.as_ref().and_then(|e| e.sender_acl_slot)
    }
    /// Records the sender's table slot for the ACLs read for this entry.
    pub fn set_sender_acl_slot(&mut self, slot: u32) {
        self.extras_mut().sender_acl_slot = Some(slot);
    }

    /// Returns true if this entry is a block or character device.
    ///
    /// Checks for S_ISBLK (0o060000) or S_ISCHR (0o020000) mode bits.
    #[inline]
    #[must_use]
    pub const fn is_device(&self) -> bool {
        let type_bits = self.mode as u32 & 0o170000;
        type_bits == 0o060000 || type_bits == 0o020000 // S_IFBLK or S_IFCHR
    }

    /// Returns true if this entry is a block device.
    #[inline]
    #[must_use]
    pub const fn is_block_device(&self) -> bool {
        self.mode as u32 & 0o170000 == 0o060000 // S_IFBLK
    }

    /// Returns true if this entry is a character device.
    #[inline]
    #[must_use]
    pub const fn is_char_device(&self) -> bool {
        self.mode as u32 & 0o170000 == 0o020000 // S_IFCHR
    }

    /// Returns true if this entry is a special file (socket or FIFO).
    #[inline]
    #[must_use]
    pub const fn is_special(&self) -> bool {
        let type_bits = self.mode as u32 & 0o170000;
        type_bits == 0o140000 || type_bits == 0o010000 // S_IFSOCK or S_IFIFO
    }

    /// Returns `true` when this entry is a live file-list slot (not a tombstone).
    ///
    /// Mirrors upstream rsync's `F_IS_ACTIVE(f)` macro, which tests
    /// `basename[0]` (rsync.h:945): a real entry always has a non-empty name,
    /// while a slot cleared by `clear_file()` (a dropped duplicate) or
    /// `flist_free()` (a reclaimed INC_RECURSE segment) has an empty name and
    /// is therefore inactive. Inactive slots keep their array position so NDX
    /// (file index) values stay aligned with the sender's un-deduped array;
    /// consumers iterate the list and skip inactive slots without renumbering.
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.name.as_os_str().is_empty()
    }

    /// Marks this entry as a dead-but-present tombstone in place.
    ///
    /// The slot keeps its array index (and therefore its NDX) so the file
    /// list stays aligned with a peer that transmitted the entry, but the
    /// entry is cleared to an inert state that every consumer skips
    /// (`is_active()` returns `false`; `is_dir()`/`is_file()` return `false`
    /// for the zeroed mode). Used by the receiver's duplicate-name clean to
    /// drop a duplicate without compacting or renumbering the list.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3475 clear_file()` - `memset(file, 0, FILE_STRUCT_LEN + 1)`
    ///   zeroes the struct (including `basename[0]`, making `F_IS_ACTIVE` false) while
    ///   leaving the slot in `flist->files[]` so following NDX values are
    ///   unaffected.
    /// - `flist.c:3634` - the receiver's dedup pass calls `clear_file()` on
    ///   the dropped duplicate.
    pub fn tombstone(&mut self) {
        self.reclaim_heap_data();
    }

    /// Releases heap-allocated data from this entry to reduce RSS.
    ///
    /// Clears the `name` (PathBuf), resets `dirname` to a shared empty arc,
    /// and drops the `extras` box. Scalar fields (size, mtime, mode, uid,
    /// gid) are zeroed. After reclamation the entry remains a valid struct
    /// but its accessors return empty/zero values.
    ///
    /// This mirrors upstream rsync's `flist_free()` which deallocates
    /// completed INC_RECURSE segments during the transfer loop. Without
    /// reclamation, all segment entries stay in memory for the entire
    /// transfer lifetime, causing 4-11x RSS amplification at scale.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3525 flist_free()` - frees completed file list segments
    /// - `sender.c:533` - sender calls `flist_free(first_flist)` on NDX_DONE
    /// - `receiver.c:863` - receiver calls `flist_free(first_flist)` on NDX_DONE
    pub fn reclaim_heap_data(&mut self) {
        self.name = PathBuf::new();
        self.dirname = empty_dirname();
        self.extras = None;
        // Zero scalar fields - not strictly necessary for memory but
        // makes reclaimed entries clearly inert.
        self.size = 0;
        self.mtime = 0;
        self.mode = 0;
        self.uid = 0;
        self.gid = 0;
        self.mtime_nsec = 0;
        self.present = 0;
    }
}

/// Returns the process-wide empty dirname shared by every reclaimed entry.
///
/// A fresh `Arc::from(Path::new(""))` per entry would allocate an `ArcInner`
/// each time, so reclaiming N entries could grow the heap instead of
/// shrinking it.
fn empty_dirname() -> Arc<Path> {
    static EMPTY: OnceLock<Arc<Path>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::from(Path::new(""))))
}
