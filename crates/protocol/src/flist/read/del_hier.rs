//! Deletion scope of the directories received below protocol 30.
//!
//! From protocol 30 on, `XMIT_NO_CONTENT_DIR` says which directories were sent
//! without their contents. Older protocols have no such bit, so the receiver
//! derives it from `XMIT_TOP_DIR` and the order of the entries: a top
//! directory opens a deletion hierarchy that covers the directories below it.
//! Every other directory, such as the implied parent `a` of `-R a/b`, holds
//! destination entries the sender never listed, and `--delete` must not sweep
//! it.

use super::FileListReader;

/// The deletion hierarchy opened by the last top directory.
///
/// # Upstream Reference
///
/// `flist.c:1023-1024` - the `del_hier_name_len` and `in_del_hier` statics of
/// `recv_file_entry()`, which outlive one entry and one list.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DeletionHierarchy {
    open: bool,
    /// Length of the top directory's wire name, 0 for the transfer root.
    name_len: usize,
}

impl FileListReader {
    /// Whether a directory received below protocol 30 is a content directory.
    ///
    /// Must run for every received directory, in wire order and before the
    /// next name is read: it reads the wire name (`lastname`) kept for prefix
    /// compression, of which `same_len` bytes repeat the previous entry's.
    ///
    /// # Upstream Reference
    ///
    /// `flist.c:1486-1505` - the pre-30 arm of `recv_file_entry()`. Its
    /// `is_implied_parent_dir()` test belongs to the receiver, which owns the
    /// requested names and clears the flag afterwards.
    pub(super) fn pre30_content_dir(
        &mut self,
        top_dir: bool,
        is_transfer_root: bool,
        same_len: usize,
    ) -> bool {
        let wire_name = self.state.prev_name();
        if top_dir {
            let name_len = if is_transfer_root {
                0
            } else if self.relative_paths && wire_name.len() > 2 && wire_name.ends_with(b"/.") {
                wire_name.len() - 2
            } else {
                wire_name.len()
            };
            self.del_hier = DeletionHierarchy {
                open: self.recurse,
                name_len,
            };
            return true;
        }

        let DeletionHierarchy { open, name_len } = self.del_hier;
        let inside = open
            && (!self.relative_paths
                || name_len == 0
                || (same_len >= name_len && wire_name.get(name_len) == Some(&b'/')));
        self.del_hier.open = inside;
        inside
    }
}
