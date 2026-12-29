//! Metadata preservation options and attribute flags.
//!
//! This module defines [`MetadataOptions`] for controlling which file attributes
//! are preserved during transfers, and [`AttrsFlags`] for fine-grained control
//! over time attribute application. Setter methods, accessor methods, and
//! attribute flag logic are split into focused submodules.

mod accessors;
mod attrs_flags;
mod destination_root;
mod setters;

#[cfg(test)]
mod tests;

pub use attrs_flags::AttrsFlags;
pub use destination_root::DestinationRoot;

use std::sync::Arc;

use crate::chmod::ChmodModifiers;
use crate::modify_window::ModifyWindow;
use crate::{GroupMapping, UserMapping};

/// Options that control metadata preservation during copy operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataOptions {
    pub(crate) preserve_owner: bool,
    pub(crate) preserve_group: bool,
    pub(crate) preserve_executability: bool,
    pub(crate) preserve_permissions: bool,
    pub(crate) preserve_times: bool,
    pub(crate) preserve_atimes: bool,
    pub(crate) preserve_crtimes: bool,
    /// Set by [`Self::omit_link_times`].
    pub(crate) omit_link_times: bool,
    pub(crate) numeric_ids: bool,
    pub(crate) fake_super: bool,
    /// `--super` (`Some(true)`) or `--no-super` (`Some(false)`); `None`
    /// leaves `am_root` to the effective uid.
    ///
    /// upstream: options.c:703-704 set `am_root` to 2 or 0, and rsync.c:667
    /// and uidlist.c:317 gate the chown and chgrp on it, not on the euid.
    pub(crate) super_mode: Option<bool>,
    pub(crate) owner_override: Option<u32>,
    pub(crate) group_override: Option<u32>,
    pub(crate) chmod: Option<ChmodModifiers>,
    pub(crate) user_mapping: Option<UserMapping>,
    pub(crate) group_mapping: Option<GroupMapping>,
    /// When true, the destination file was newly created during this transfer.
    /// upstream: rsync.c:dest_mode() uses `exists` parameter to distinguish
    /// between new and existing files for permission computation.
    pub(crate) destination_is_new: bool,
    /// When true, `--keep-dirlinks` is active: dest-side symlinks pointing to
    /// real directories are followed instead of being replaced.
    ///
    /// upstream: generator.c:2153 - `gen_entry_stat(fname, file, &sx.st, keep_dirlinks && is_dir)`
    /// resolves symlinked dest dirs at stat time, so subsequent chmod/chown
    /// operations land on the canonical real path. We mirror that by bypassing
    /// the dirfd-anchored sandbox in `secure_chmod_at` when this flag is set:
    /// the user has explicitly opted into following dest-side symlinks, which
    /// is incompatible with `secure_open_dir`'s ELOOP/ENOTDIR rejection of
    /// symlinked parents.
    pub(crate) keep_dirlinks: bool,
    /// The operator-named destination root, when the caller knows it.
    ///
    /// Upstream resolves the destination exactly once, before any entry is
    /// touched: `main.c:810` calls `change_dir(dest_path, CD_NORMAL)`. For a
    /// non-daemon receiver that is a plain `chdir`; for a daemon it walks the
    /// path with `open_no_attacker_symlinks` and `fchdir`s the result
    /// (`util1.c` `change_dir`). Either way the root never reappears as a path
    /// component, so the per-entry syscalls - `do_lchown` is a bare
    /// `lchown(2)` - always see a real directory.
    ///
    /// oc keeps absolute paths instead, so without the root every entry's
    /// parent is walked from `/` and a symlink the operator put anywhere in
    /// the destination path is refused. Recording it here lets `parent_walk`
    /// trust the operator's prefix without widening the walk for anything
    /// below the root.
    pub(crate) destination_root: Option<Arc<DestinationRoot>>,
    /// Tolerance for deciding whether an existing destination already carries
    /// the entry's mtime, so the timestamp apply can be skipped.
    ///
    /// upstream: rsync.c:494 `same_mtime()` compares through util1.c:1867
    /// `same_time()` under `modify_window` unless `ATTRS_ACCURATE_TIME` is set.
    /// Defaults to nanosecond-exact so a caller that does not model the window
    /// still stamps any sub-second difference.
    pub(crate) modify_window: ModifyWindow,
}

impl MetadataOptions {
    /// Creates a new [`MetadataOptions`] value with defaults applied.
    ///
    /// By default the options preserve permissions and timestamps while leaving
    /// ownership disabled so callers can opt-in as needed.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            preserve_owner: false,
            preserve_group: false,
            preserve_executability: false,
            preserve_permissions: true,
            preserve_times: true,
            preserve_atimes: false,
            preserve_crtimes: false,
            omit_link_times: false,
            numeric_ids: false,
            fake_super: false,
            super_mode: None,
            owner_override: None,
            group_override: None,
            chmod: None,
            user_mapping: None,
            group_mapping: None,
            destination_is_new: false,
            keep_dirlinks: false,
            destination_root: None,
            modify_window: ModifyWindow::from_secs(-1),
        }
    }
}

impl Default for MetadataOptions {
    fn default() -> Self {
        Self::new()
    }
}
