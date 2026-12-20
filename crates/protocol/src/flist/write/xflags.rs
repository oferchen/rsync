//! Transmission flag (xflags) calculation for file list entries.
//!
//! Computes compressed flags that indicate which fields differ from the
//! previous entry, enabling delta compression of the file list.
//!
//! # Upstream Reference
//!
//! See `flist.c:send_file_entry()` lines 487-562 for the xflags calculation.

use super::super::entry::FileEntry;
use super::super::flags::{
    XMIT_CRTIME_EQ_MTIME, XMIT_GROUP_NAME_FOLLOWS, XMIT_HLINK_FIRST, XMIT_HLINKED, XMIT_LONG_NAME,
    XMIT_MOD_NSEC, XMIT_NO_CONTENT_DIR, XMIT_RDEV_MINOR_8_PRE30, XMIT_SAME_ATIME,
    XMIT_SAME_DEV_PRE30, XMIT_SAME_GID, XMIT_SAME_MODE, XMIT_SAME_NAME, XMIT_SAME_RDEV_MAJOR,
    XMIT_SAME_TIME, XMIT_SAME_UID, XMIT_TOP_DIR, XMIT_USER_NAME_FOLLOWS,
};
use super::FileListWriter;

impl FileListWriter {
    /// Calculates transmission flags (xflags) for an entry based on comparison with previous entry.
    ///
    /// The xflags are a compressed representation of which fields differ from the previous entry
    /// and control what data is transmitted on the wire. This enables delta compression of the
    /// file list by omitting unchanged fields.
    ///
    /// # Wire Format
    ///
    /// The xflags are divided into three bytes:
    /// - **Byte 0 (bits 0-7)**: Basic flags, always present
    /// - **Byte 1 (bits 8-15)**: Extended flags, present when `XMIT_EXTENDED_FLAGS` is set
    /// - **Byte 2 (bits 16-23)**: Extra flags, used in varint mode for creation time
    ///
    /// # Basic Flags (byte 0)
    ///
    /// | Flag | Bit | Meaning |
    /// |------|-----|---------|
    /// | `XMIT_TOP_DIR` | 0 | Entry is a command-line argument directory |
    /// | `XMIT_SAME_MODE` | 1 | Mode unchanged from previous entry |
    /// | `XMIT_SAME_RDEV_PRE28` | 2 | Same rdev (protocol < 28 only) |
    /// | `XMIT_SAME_UID` | 3 | UID unchanged from previous entry |
    /// | `XMIT_SAME_GID` | 4 | GID unchanged from previous entry |
    /// | `XMIT_SAME_NAME` | 5 | Name shares prefix with previous entry |
    /// | `XMIT_LONG_NAME` | 6 | Name suffix > 255 bytes |
    /// | `XMIT_SAME_TIME` | 7 | Mtime unchanged from previous entry |
    ///
    /// # Extended Flags (byte 1, when `XMIT_EXTENDED_FLAGS` set)
    ///
    /// | Flag | Bit | Meaning |
    /// |------|-----|---------|
    /// | `XMIT_SAME_RDEV_MAJOR` | 8 | Same rdev major (protocol 28+, devices/specials) |
    /// | `XMIT_NO_CONTENT_DIR` | 8 | Directory has no content (protocol 30+, directories) |
    /// | `XMIT_HLINKED` | 9 | Entry is a hardlink (protocol 28+) |
    /// | `XMIT_SAME_DEV_PRE30` | 10 | Same hardlink device (protocol 28-29) |
    /// | `XMIT_USER_NAME_FOLLOWS` | 10 | User name follows UID (protocol 30+) |
    /// | `XMIT_RDEV_MINOR_8_PRE30` | 11 | Rdev minor fits in byte (protocol 28-29) |
    /// | `XMIT_GROUP_NAME_FOLLOWS` | 11 | Group name follows GID (protocol 30+) |
    /// | `XMIT_HLINK_FIRST` | 12 | First occurrence of hardlink (protocol 30+) |
    /// | `XMIT_IO_ERROR_ENDLIST` | 12 | End marker with I/O error (protocol 31+) |
    /// | `XMIT_MOD_NSEC` | 13 | Mtime has nanoseconds (protocol 31+) |
    /// | `XMIT_SAME_ATIME` | 14 | Atime unchanged (when preserving atimes) |
    ///
    /// # Arguments
    ///
    /// * `entry` - The file entry to calculate flags for
    /// * `same_len` - Number of bytes shared with previous entry's name (prefix compression)
    /// * `suffix_len` - Length of the name suffix (portion not shared with previous)
    ///
    /// # Upstream Reference
    ///
    /// See `flist.c:send_file_entry()` lines 487-562 for the xflags calculation logic.
    pub(super) fn calculate_xflags(
        &self,
        entry: &FileEntry,
        same_len: usize,
        suffix_len: usize,
    ) -> u32 {
        let mut xflags = self.calculate_basic_flags(entry, same_len, suffix_len);
        xflags |= self.calculate_device_flags(entry);
        xflags |= self.calculate_hardlink_flags(entry);
        xflags |= self.calculate_owner_name_flags(entry, xflags);
        xflags |= self.calculate_time_flags(entry);
        xflags |= self.calculate_directory_flags(entry);
        xflags
    }

    /// Calculates basic transmission flags for mode, time, uid, gid, and name compression.
    ///
    /// These flags occupy byte 0 of the xflags field and are common across all protocol versions.
    #[inline]
    fn calculate_basic_flags(&self, entry: &FileEntry, same_len: usize, suffix_len: usize) -> u32 {
        let mut xflags: u32 = 0;

        // upstream: flist.c:735-743 - from protocol 30 an implied parent goes
        // out as `XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR`; below 30 the byte is
        // `file->flags & FLAG_TOP_DIR`, which send_implied_dirs() cleared
        // (flist.c:2467). oc keeps an implied parent as top_dir without
        // content_dir, so below 30 only a content top dir carries the bit: a
        // receiver of that era opens a --delete hierarchy at every
        // XMIT_TOP_DIR (flist.c:1486-1496).
        if entry.is_dir() && entry.top_dir() && (self.protocol.as_u8() >= 30 || entry.content_dir())
        {
            xflags |= u32::from(XMIT_TOP_DIR);
        }

        if entry.mode() == self.state.prev_mode() {
            xflags |= u32::from(XMIT_SAME_MODE);
        }

        if entry.mtime() == self.state.prev_mtime() {
            xflags |= u32::from(XMIT_SAME_TIME);
        }

        // upstream: flist.c:787-788 - set XMIT_SAME_UID when !preserve_uid OR
        // (uid matches previous AND not the first entry). The *lastname guard
        // prevents false "same" on the first entry where prev_uid is zero.
        let entry_uid = entry.uid().unwrap_or(0);
        let not_first_entry = !self.state.prev_name().is_empty();
        if !self.preserve.uid || (entry_uid == self.state.prev_uid() && not_first_entry) {
            xflags |= u32::from(XMIT_SAME_UID);
        }

        // upstream: flist.c:797-798 - same pattern as UID
        let entry_gid = entry.gid().unwrap_or(0);
        if !self.preserve.gid || (entry_gid == self.state.prev_gid() && not_first_entry) {
            xflags |= u32::from(XMIT_SAME_GID);
        }

        if same_len > 0 {
            xflags |= u32::from(XMIT_SAME_NAME);
        }

        if suffix_len > 255 {
            xflags |= u32::from(XMIT_LONG_NAME);
        }

        xflags
    }

    /// Calculates device-related flags for block/character devices and special files.
    ///
    /// Handles XMIT_SAME_RDEV_MAJOR and XMIT_RDEV_MINOR_8_PRE30 flags.
    /// These flags occupy byte 1 (shifted by 8 bits).
    #[inline]
    fn calculate_device_flags(&self, entry: &FileEntry) -> u32 {
        let mut xflags: u32 = 0;

        let is_device = entry.is_device();
        let is_special = entry.is_special();

        // upstream: flist.c:send_file_entry() checks preserve_devices for
        // IS_DEVICE and preserve_specials for IS_SPECIAL separately
        let needs_rdev = (self.preserve.devices && is_device)
            || (self.preserve.specials && is_special && self.protocol.as_u8() < 31);

        if !needs_rdev {
            return xflags;
        }

        if is_special {
            // upstream: flist.c:774-784 - special files don't need a real rdev.
            // Set XMIT_SAME_RDEV_MAJOR unconditionally for efficiency, and
            // also XMIT_RDEV_MINOR_8_PRE30 for protocol 28-29.
            xflags |= u32::from(XMIT_SAME_RDEV_MAJOR) << 8;
            if self.protocol.as_u8() >= 28 && self.protocol.as_u8() < 30 {
                xflags |= u32::from(XMIT_RDEV_MINOR_8_PRE30) << 8;
            }
        } else {
            let major = entry.rdev_major().unwrap_or(0);
            if major == self.state.prev_rdev_major() {
                xflags |= u32::from(XMIT_SAME_RDEV_MAJOR) << 8;
            }
            // Protocol 28-29: set XMIT_RDEV_MINOR_8_PRE30 when minor fits in a byte.
            if self.protocol.as_u8() >= 28 && self.protocol.as_u8() < 30 {
                let minor = entry.rdev_minor().unwrap_or(0);
                if minor <= 0xFF {
                    xflags |= u32::from(XMIT_RDEV_MINOR_8_PRE30) << 8;
                }
            }
        }

        xflags
    }

    /// Calculates hardlink-related flags for protocol 28+.
    ///
    /// Handles XMIT_HLINKED, XMIT_HLINK_FIRST (protocol 30+) and
    /// XMIT_SAME_DEV_PRE30 (protocol 28-29).
    #[inline]
    fn calculate_hardlink_flags(&self, entry: &FileEntry) -> u32 {
        let mut xflags: u32 = 0;

        if !self.preserve.hard_links || entry.is_dir() {
            return xflags;
        }

        if self.protocol.as_u8() >= 30 {
            if let Some(idx) = entry.hardlink_idx() {
                xflags |= u32::from(XMIT_HLINKED) << 8;
                if idx == u32::MAX {
                    xflags |= u32::from(XMIT_HLINK_FIRST) << 8;
                }
            }
        } else if self.protocol.as_u8() >= 28
            && let Some(dev) = entry.hardlink_dev()
        {
            // upstream: flist.c:854 - XMIT_HLINKED set for ALL hardlink entries,
            // not just protocol 30+. Protocol 28-29 also sets this flag.
            xflags |= u32::from(XMIT_HLINKED) << 8;
            if dev == self.state.prev_hardlink_dev() {
                xflags |= u32::from(XMIT_SAME_DEV_PRE30) << 8;
            }
        }

        xflags
    }

    /// Calculates user/group name flags for protocol 30+.
    ///
    /// Handles XMIT_USER_NAME_FOLLOWS and XMIT_GROUP_NAME_FOLLOWS.
    /// These require the corresponding SAME_UID/SAME_GID flags to NOT be set.
    ///
    /// # Upstream Reference
    ///
    /// `flist.c:789-790,799-800` gates the inline name flags on `inc_recurse`:
    /// `if (inc_recurse && user_name) xflags |= XMIT_USER_NAME_FOLLOWS`. Without
    /// incremental recursion there is no per-file inline name; the names travel
    /// only in the trailing id-list (`send_id_lists`, uidlist.c). Setting the
    /// flag when `!inc_recurse` would emit names both inline and in the trailer,
    /// diverging from upstream's wire encoding.
    #[inline]
    fn calculate_owner_name_flags(&self, entry: &FileEntry, current_flags: u32) -> u32 {
        let mut xflags: u32 = 0;

        if self.protocol.as_u8() < 30 || !self.name_follows {
            return xflags;
        }

        // upstream: flist.c:791-794 - add_uid() returns the name only on the
        // id's first sighting in this transfer (uidlist.c:340-354).
        if self.preserve.uid
            && self.user_name_of(entry).is_some()
            && (current_flags & u32::from(XMIT_SAME_UID)) == 0
            && !self.id_sightings.has_uid(entry.uid().unwrap_or(0))
        {
            xflags |= u32::from(XMIT_USER_NAME_FOLLOWS) << 8;
        }

        if self.preserve.gid
            && self.group_name_of(entry).is_some()
            && (current_flags & u32::from(XMIT_SAME_GID)) == 0
            && !self.id_sightings.has_gid(entry.gid().unwrap_or(0))
        {
            xflags |= u32::from(XMIT_GROUP_NAME_FOLLOWS) << 8;
        }

        xflags
    }

    /// Calculates time-related flags including atime, crtime, and mtime nanoseconds.
    ///
    /// Handles XMIT_SAME_ATIME, XMIT_CRTIME_EQ_MTIME, and XMIT_MOD_NSEC.
    #[inline]
    fn calculate_time_flags(&self, entry: &FileEntry) -> u32 {
        let mut xflags: u32 = 0;

        if self.preserve.atimes && !entry.is_dir() && entry.atime() == self.state.prev_atime() {
            xflags |= u32::from(XMIT_SAME_ATIME) << 8;
        }

        // XMIT_CRTIME_EQ_MTIME occupies bit 17, which is only transmitted in varint
        // flag encoding. In non-varint mode (protocol 28-29 two-byte flags), bits 16+
        // are not on the wire, so setting this flag would cause the writer to skip
        // crtime while the reader still expects it - leading to deserialization
        // misalignment.
        if self.use_varint_flags() && self.preserve.crtimes && entry.crtime() == entry.mtime() {
            xflags |= u32::from(XMIT_CRTIME_EQ_MTIME) << 16;
        }

        if self.protocol.as_u8() >= 31 && entry.mtime_nsec() != 0 {
            xflags |= u32::from(XMIT_MOD_NSEC) << 8;
        }

        xflags
    }

    /// Calculates directory-specific flags for protocol 30+.
    ///
    /// Handles XMIT_NO_CONTENT_DIR flag which indicates a directory
    /// whose contents should not be transferred.
    #[inline]
    fn calculate_directory_flags(&self, entry: &FileEntry) -> u32 {
        let mut xflags: u32 = 0;

        // XMIT_NO_CONTENT_DIR shares its bit position with XMIT_SAME_RDEV_MAJOR
        // (directories vs devices), so the flag is gated on entry.is_dir().
        if entry.is_dir() && self.protocol.as_u8() >= 30 && !entry.content_dir() {
            xflags |= u32::from(XMIT_NO_CONTENT_DIR) << 8;
        }

        xflags
    }
}
