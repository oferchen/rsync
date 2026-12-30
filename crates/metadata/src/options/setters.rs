//! Builder-pattern setter methods for `MetadataOptions`.
//!
//! Each setter consumes and returns `self`, enabling fluent configuration
//! chains. These methods control which metadata attributes are preserved
//! during file transfers.

use crate::chmod::ChmodModifiers;
use crate::modify_window::ModifyWindow;
use crate::{GroupMapping, UserMapping};

use super::MetadataOptions;

impl MetadataOptions {
    /// Requests that ownership be preserved when applying metadata.
    #[must_use]
    pub const fn preserve_owner(mut self, preserve: bool) -> Self {
        self.preserve_owner = preserve;
        self
    }

    /// Requests that the group be preserved when applying metadata.
    #[must_use]
    pub const fn preserve_group(mut self, preserve: bool) -> Self {
        self.preserve_group = preserve;
        self
    }

    /// Requests that executability be preserved when applying metadata.
    #[must_use]
    #[doc(alias = "--executability")]
    #[doc(alias = "-E")]
    pub const fn preserve_executability(mut self, preserve: bool) -> Self {
        self.preserve_executability = preserve;
        self
    }

    /// Requests that permissions be preserved when applying metadata.
    #[must_use]
    #[doc(alias = "--perms")]
    pub const fn preserve_permissions(mut self, preserve: bool) -> Self {
        self.preserve_permissions = preserve;
        self
    }

    /// Requests that timestamps be preserved when applying metadata.
    #[must_use]
    #[doc(alias = "--times")]
    pub const fn preserve_times(mut self, preserve: bool) -> Self {
        self.preserve_times = preserve;
        self
    }

    /// Requests that access times be preserved when applying metadata.
    ///
    /// When enabled, the source file's access time (atime) is preserved on the
    /// destination instead of using the current time or the mtime. This corresponds
    /// to the `-U` / `--atimes` flag in upstream rsync.
    ///
    /// Access time preservation only applies to non-directory entries, matching
    /// upstream rsync semantics where directories never have their atime set.
    #[must_use]
    #[doc(alias = "--atimes")]
    #[doc(alias = "-U")]
    pub const fn preserve_atimes(mut self, preserve: bool) -> Self {
        self.preserve_atimes = preserve;
        self
    }

    /// Requests that creation times be preserved when applying metadata.
    ///
    /// When enabled, the source file's creation time (birth time) is preserved
    /// on the destination. This corresponds to the `-N` / `--crtimes` flag in
    /// upstream rsync. Creation time setting is only supported on macOS; on
    /// other platforms the flag is accepted but has no effect.
    #[must_use]
    #[doc(alias = "--crtimes")]
    #[doc(alias = "-N")]
    pub const fn preserve_crtimes(mut self, preserve: bool) -> Self {
        self.preserve_crtimes = preserve;
        self
    }

    /// Requests that no time of a symlink be changed, whatever the other
    /// options preserve.
    #[must_use]
    #[doc(alias = "--omit-link-times")]
    #[doc(alias = "-J")]
    pub const fn omit_link_times(mut self, omit: bool) -> Self {
        self.omit_link_times = omit;
        self
    }

    /// Requests that UID/GID preservation use numeric identifiers instead of mapping by name.
    #[must_use]
    #[doc(alias = "--numeric-ids")]
    pub const fn numeric_ids(mut self, numeric: bool) -> Self {
        self.numeric_ids = numeric;
        self
    }

    /// Enables fake-super mode for metadata preservation.
    ///
    /// When enabled, privileged metadata (ownership, device numbers) that cannot
    /// be applied directly is stored in extended attributes (`user.rsync.%stat`)
    /// instead. This allows backup/restore without requiring root privileges.
    #[must_use]
    #[doc(alias = "--fake-super")]
    pub const fn fake_super(mut self, enabled: bool) -> Self {
        self.fake_super = enabled;
        self
    }

    /// Records `--super` (`Some(true)`) or `--no-super` (`Some(false)`), which
    /// replace the effective uid as upstream's `am_root` for the ownership
    /// gates.
    #[must_use]
    #[doc(alias = "--super")]
    #[doc(alias = "--no-super")]
    pub const fn super_mode(mut self, mode: Option<bool>) -> Self {
        self.super_mode = mode;
        self
    }

    /// Applies an explicit ownership override using numeric identifiers.
    ///
    /// When set, the override takes precedence over [`Self::preserve_owner`]
    /// and [`Self::numeric_ids`] by forcing the supplied UID regardless of the
    /// source metadata. This mirrors the behaviour of rsync's `--chown`
    /// receiver-side handling.
    #[must_use]
    pub const fn with_owner_override(mut self, owner: Option<u32>) -> Self {
        self.owner_override = owner;
        self
    }

    /// Applies an explicit group override using numeric identifiers.
    ///
    /// When set, the override takes precedence over [`Self::preserve_group`]
    /// and [`Self::numeric_ids`] by forcing the supplied GID regardless of the
    /// source metadata. This mirrors the behaviour of rsync's `--chown`
    /// receiver-side handling.
    #[must_use]
    pub const fn with_group_override(mut self, group: Option<u32>) -> Self {
        self.group_override = group;
        self
    }

    /// Supplies chmod modifiers that should be applied after metadata is
    /// preserved.
    #[must_use]
    pub fn with_chmod(mut self, modifiers: Option<ChmodModifiers>) -> Self {
        self.chmod = modifiers;
        self
    }

    /// Records which of the chmod modifiers are a daemon module's `incoming
    /// chmod`. They also hold for a backup, which `--chmod` does not change.
    ///
    /// upstream: rsync 3.5.3 rsync.c `set_file_attrs()` - `daemon_chmod_modes`
    #[must_use]
    pub fn with_incoming_chmod(mut self, modifiers: Option<ChmodModifiers>) -> Self {
        self.incoming_chmod = modifiers;
        self
    }

    /// Turns the options of a transfer into those that finish a copied backup.
    ///
    /// The backup is created private, so on Unix it gets the mode of the old file
    /// without `--perms` too. `--chmod` is for the files that are sent and does not
    /// change it; a daemon's `incoming chmod` does, see [`Self::with_incoming_chmod`].
    ///
    /// upstream: rsync 3.5.3 rsync.c `set_file_attrs()` sets `file->mode`, which
    /// backup.c `make_backup_inner()` read from the old file.
    #[must_use]
    pub fn for_backup(self) -> Self {
        #[cfg(unix)]
        {
            let incoming_chmod = self.incoming_chmod.clone();
            self.preserve_permissions(true).with_chmod(incoming_chmod)
        }
        #[cfg(not(unix))]
        {
            self
        }
    }

    /// Applies a custom user mapping derived from `--usermap`.
    #[must_use]
    pub fn with_user_mapping(mut self, mapping: Option<UserMapping>) -> Self {
        self.user_mapping = mapping;
        self
    }

    /// Applies a custom group mapping derived from `--groupmap`.
    #[must_use]
    pub fn with_group_mapping(mut self, mapping: Option<GroupMapping>) -> Self {
        self.group_mapping = mapping;
        self
    }

    /// Marks the destination as newly created during this transfer.
    ///
    /// upstream: rsync.c:dest_mode() uses `exists` to determine whether to
    /// apply umask-masked source permissions (new file) or keep existing
    /// permissions (existing file).
    #[must_use]
    pub const fn with_destination_is_new(mut self, is_new: bool) -> Self {
        self.destination_is_new = is_new;
        self
    }

    /// Records the operator-named destination root.
    ///
    /// Only callers that genuinely know the operator's destination argument
    /// should set this; leaving it unset keeps every path fully confined. See
    /// `MetadataOptions::destination_root` for why upstream never needs the
    /// equivalent. Share one [`DestinationRoot`](crate::DestinationRoot) across
    /// a transfer so its directory is pinned once.
    #[must_use]
    pub fn with_destination_root(
        mut self,
        root: Option<std::sync::Arc<crate::DestinationRoot>>,
    ) -> Self {
        self.destination_root = root;
        self
    }

    /// Records the `--modify-window` tolerance used to decide whether an
    /// existing destination mtime already matches the entry.
    ///
    /// upstream: rsync.c:759 - `set_file_attrs()` skips the utimes when
    /// `same_mtime()` holds; without `ATTRS_ACCURATE_TIME` that is
    /// `same_time()` under `modify_window` (util1.c:1867).
    #[must_use]
    pub const fn with_modify_window(mut self, window: ModifyWindow) -> Self {
        self.modify_window = window;
        self
    }
}
