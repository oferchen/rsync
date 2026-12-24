//! The receiver half's handling of a sender echo that is not a transfer.
//!
//! upstream: receiver.c:912-923 - after `read_ndx_and_attrs()` the receiver
//! reads the full xattr values the generator asked for and, for an item that
//! is not transferred, runs `set_file_attrs()` again so those values land.

use std::path::{Path, PathBuf};

use metadata::{AttrsFlags, MetadataOptions, apply_metadata_with_attrs_flags};
use protocol::flist::FileEntry;

use crate::generator::ItemFlags;
use crate::receiver::ReceiverContext;
use crate::receiver::wire::SenderAttrs;

/// upstream: receiver.c:922 - `BITS_SET(iflags, ITEM_XNAME_FOLLOWS|ITEM_LOCAL_CHANGE)`,
/// a hard-link row, whose attributes its leader already carries.
const HARD_LINK_ROW: u32 = ItemFlags::ITEM_XNAME_FOLLOWS | ItemFlags::ITEM_LOCAL_CHANGE;

/// Reports whether upstream's receiver re-runs `set_file_attrs()` for an echo
/// carrying these item flags.
///
/// upstream: receiver.c:919-923
const fn echo_sets_attrs(iflags: u32) -> bool {
    iflags & ItemFlags::ITEM_TRANSFER == 0
        && iflags & ItemFlags::ITEM_REPORT_XATTR != 0
        && iflags & HARD_LINK_ROW != HARD_LINK_ROW
}

impl ReceiverContext {
    /// Applies what a non-transfer echo carries to its destination entry: the
    /// full xattr values that complete the entry's abbreviated ones, then the
    /// entry's attributes, reporting a failed step under the `[receiver]` tag.
    ///
    /// `entry` is the caller's own copy: the echo of a segment's last row can
    /// arrive after that segment's file-list storage was released.
    ///
    /// The generator half could set an abbreviated xattr only when the
    /// destination already held its value; the values arrive here, so without
    /// this step a large xattr on an otherwise up-to-date file is never set.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:913-915` - `recv_xattr_request(file, f_in)`
    /// - `receiver.c:921-923` - `set_file_attrs(fname, file, NULL, fname, 0)`
    /// - `rsync.c:716` - `set_xattr()` precedes the times, owner and mode steps
    /// - `rsync.c:524` - a dry run leaves `set_file_attrs()` at once
    pub(in crate::receiver) fn apply_non_transfer_echo<W>(
        &self,
        writer: &mut W,
        dest_dir: &Path,
        metadata_opts: &MetadataOptions,
        entry: &FileEntry,
        attrs: &SenderAttrs,
        metadata_errors: &mut Vec<(PathBuf, String)>,
    ) where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let flags = &self.config.flags;
        if !flags.xattrs
            || flags.dry_run
            || flags.only_write_batch
            || !echo_sets_attrs(u32::from(attrs.iflags))
        {
            return;
        }
        let path = if entry.path().as_os_str() == "." {
            dest_dir.to_path_buf()
        } else {
            dest_dir.join(entry.path())
        };
        self.record_xattr_values(entry, &attrs.xattr_values);
        if let Some(xattr_list) = self.resolve_xattr_list(entry) {
            let filter = self.xattr_name_filter().map(|set| {
                move |name: &str| set.xattr_name_allowed(name, filters::XattrSide::Receiver)
            });
            if let Err(e) = crate::receiver::apply_xattr_list(
                &path,
                &xattr_list,
                !entry.is_symlink(),
                Some(&path),
                filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool),
                Some(dest_dir),
                self.config.am_root(),
            ) {
                metadata_errors.push((path.clone(), e.to_string()));
            }
        }
        if let Err(e) =
            apply_metadata_with_attrs_flags(&path, entry, metadata_opts, None, AttrsFlags::empty())
        {
            let _ = self.emit_attrs_failure(writer, dest_dir, &e, crate::role_trailer::RECEIVER);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// upstream: receiver.c:919-923 - only an xattr report on an item that is
    /// neither transferred nor a hard-link row re-runs `set_file_attrs()`; a
    /// transfer sets its attributes when the file is finished instead.
    #[test]
    fn only_an_untransferred_xattr_report_sets_attrs() {
        let xattr = ItemFlags::ITEM_REPORT_XATTR;
        assert!(echo_sets_attrs(xattr));
        assert!(echo_sets_attrs(xattr | ItemFlags::ITEM_LOCAL_CHANGE));
        assert!(echo_sets_attrs(xattr | ItemFlags::ITEM_XNAME_FOLLOWS));
        assert!(!echo_sets_attrs(xattr | HARD_LINK_ROW));
        assert!(!echo_sets_attrs(xattr | ItemFlags::ITEM_TRANSFER));
        assert!(!echo_sets_attrs(ItemFlags::ITEM_REPORT_TIME));
    }
}
