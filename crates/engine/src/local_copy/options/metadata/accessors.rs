//! Read-only accessor methods for metadata preservation settings on
//! [`LocalCopyOptions`](super::super::types::LocalCopyOptions).
//!
//! Each accessor borrows `&self` and returns the current value of its
//! corresponding metadata field. Platform-conditional accessors (ACLs,
//! xattrs) are gated behind the same `cfg` flags as their setter
//! counterparts.

use ::metadata::{ChmodModifiers, CopyAsIds, GroupMapping, UserMapping};

use super::super::types::LocalCopyOptions;

impl LocalCopyOptions {
    /// Reports whether ownership preservation has been requested.
    #[must_use]
    pub const fn preserve_owner(&self) -> bool {
        self.preserve_owner
    }

    /// Returns the configured ownership override, if any.
    pub const fn owner_override(&self) -> Option<u32> {
        self.owner_override
    }

    /// Reports whether group preservation has been requested.
    #[must_use]
    pub const fn preserve_group(&self) -> bool {
        self.preserve_group
    }

    /// Returns the configured group override, if any.
    pub const fn group_override(&self) -> Option<u32> {
        self.group_override
    }

    /// Returns the resolved `--copy-as` identifiers, if any.
    ///
    /// When present, the receiver should switch effective UID/GID before
    /// file I/O operations.
    pub const fn copy_as_ids(&self) -> Option<&CopyAsIds> {
        self.copy_as.as_ref()
    }

    /// Returns the configured chmod modifiers, if any.
    pub const fn chmod(&self) -> Option<&ChmodModifiers> {
        self.chmod.as_ref()
    }

    /// Returns the configured user mapping, if any.
    pub const fn user_mapping(&self) -> Option<&UserMapping> {
        self.user_mapping.as_ref()
    }

    /// Returns the configured group mapping, if any.
    pub const fn group_mapping(&self) -> Option<&GroupMapping> {
        self.group_mapping.as_ref()
    }

    /// Reports whether permissions should be preserved.
    #[must_use]
    pub const fn preserve_permissions(&self) -> bool {
        self.preserve_permissions
    }

    /// Reports whether executability should be preserved.
    #[must_use]
    pub const fn preserve_executability(&self) -> bool {
        self.preserve_executability
    }

    /// Reports whether timestamps should be preserved.
    #[must_use]
    pub const fn preserve_times(&self) -> bool {
        self.preserve_times
    }

    /// Reports whether access times should be preserved.
    #[must_use]
    pub const fn preserve_atimes(&self) -> bool {
        self.preserve_atimes
    }

    /// Reports whether creation times should be preserved.
    #[must_use]
    pub const fn preserve_crtimes(&self) -> bool {
        self.preserve_crtimes
    }

    /// Reports whether directory modification times should be skipped during
    /// metadata preservation.
    ///
    /// A plain `--backup` without `--backup-dir` implies omit-dir-times so a
    /// directory's mtime is never applied - upstream `options.c:2548-2549`
    /// (`if (make_backups && !backup_dir) omit_dir_times = -1;`) feeding
    /// `rsync.c:719-721` (`ATTRS_SKIP_MTIME` for directories). The implication is
    /// receiver/local-side only; it is never advertised as the sender `-O`
    /// letter, which stays gated on the explicit flag (`options.c:2822`,
    /// `omit_dir_times > 0`).
    #[must_use]
    pub const fn omit_dir_times_enabled(&self) -> bool {
        self.omit_dir_times || (self.backup && self.backup_dir.is_none())
    }

    /// Returns whether symbolic link timestamps should be skipped.
    #[must_use]
    pub const fn omit_link_times_enabled(&self) -> bool {
        self.omit_link_times
    }

    #[cfg(all(any(unix, windows), feature = "acl"))]
    /// Returns whether POSIX ACLs should be preserved.
    #[must_use]
    pub const fn preserve_acls(&self) -> bool {
        self.preserve_acls
    }

    #[cfg(all(any(unix, windows), feature = "acl"))]
    /// Reports whether ACL preservation is enabled.
    #[must_use]
    pub const fn acls_enabled(&self) -> bool {
        self.preserve_acls
    }

    /// Reports whether numeric UID/GID preservation has been requested.
    #[must_use]
    pub const fn numeric_ids_enabled(&self) -> bool {
        self.numeric_ids
    }

    /// Reports the configured `--super` mode.
    pub const fn super_mode_setting(&self) -> Option<bool> {
        self.super_mode
    }

    /// Returns whether super-user activities should be attempted.
    ///
    /// When `--super` is explicitly set, that value is returned directly.
    /// Otherwise the decision falls back to checking whether the effective
    /// user is root (UID 0 on Unix). When `--fake-super` is active, the
    /// result is forced to `false` so callers route privileged operations
    /// (chown, mknod, mkfifo) through the fake-super xattr placeholder
    /// path, mirroring upstream's `am_root < 0` sentinel.
    /// upstream: options.c:95 - am_root tri-state: 0 normal, 1 root, 2 --super,
    ///                          -1 --fake-super (negative is "fake")
    /// upstream: clientserver.c:1202-1205 - daemon `fake super = yes` forces am_root=-1
    /// upstream: syscall.c do_mknod() - am_root<0 sentinel substitutes 0600 placeholder
    #[must_use]
    pub fn am_root(&self) -> bool {
        let (super_mode, fake_super) = self.am_root_options();
        effective_am_root(super_mode, fake_super)
    }

    /// Reports whether `--fake-super` mode is in effect.
    ///
    /// False under `--copy-as`, which resets `am_root` from the new uid (see
    /// `am_root_options`).
    #[must_use]
    pub fn fake_super_enabled(&self) -> bool {
        self.am_root_options().1
    }

    /// The `--super`/`--no-super` setting and `--fake-super` flag that still
    /// govern `am_root`.
    ///
    /// upstream: main.c:315 `am_root = (our_uid == ROOT_UID);` - after the
    /// `--copy-as` switch, `become_copy_as_user()` re-derives `am_root` from
    /// the new uid, discarding `--super`, `--no-super` and `--fake-super`.
    pub(crate) fn am_root_options(&self) -> (Option<bool>, bool) {
        if self.copy_as.is_some() {
            (None, false)
        } else {
            (self.super_mode, self.fake_super)
        }
    }
}

/// Resolves the effective `am_root` boolean for privilege-gated operations.
///
/// Mirrors upstream rsync's `am_root` tri-state: when `fake_super` is set,
/// the result is `false` regardless of `super_mode` (matching upstream's
/// `am_root = -1` sentinel that demotes privileged paths to the
/// fake-super xattr placeholder branch). Otherwise the explicit `--super`
/// flag wins, falling back to the effective UID check.
/// upstream: options.c:95 - am_root tri-state, -1 is "fake-super"
/// upstream: syscall.c do_mknod() - am_root<0 sentinel substitutes 0600 placeholder
#[must_use]
pub(super) fn effective_am_root(super_mode: Option<bool>, fake_super: bool) -> bool {
    if fake_super {
        return false;
    }
    match super_mode {
        Some(value) => value,
        None => is_effective_root(),
    }
}

/// Returns whether the current process is running as the effective root user.
///
/// Delegates to [`metadata::am_root`], the single answer to this question
/// (also used by `am_root_nonzero` and the metadata-sync options),
/// which reads the cached **libc** `geteuid` and honours the `--copy-as`
/// privilege drop. It is `false` on Windows, matching upstream's `am_root = 0`
/// on platforms without POSIX uid semantics.
///
/// upstream: `main.c:1875` `our_uid = MY_UID()` - the libc `geteuid()`
/// (`rsync.h:1457`), re-sampled by `become_copy_as_user()` after the
/// `--copy-as` drop. A raw `geteuid` syscall answers neither: `fakeroot`
/// interposes the libc symbol and not the syscall, so it reports the real
/// unprivileged uid in exactly the runs where upstream believes it is root.
pub(super) fn is_effective_root() -> bool {
    ::metadata::am_root()
}

#[cfg(all(any(unix, windows), feature = "xattr"))]
impl LocalCopyOptions {
    /// Reports whether extended attribute preservation has been requested.
    ///
    /// On Windows the "extended attributes" surface is NTFS Alternate Data
    /// Streams; the Windows `CopyFileExW` fast path consults this to decide
    /// whether the streams the kernel copied must be stripped afterwards.
    #[must_use]
    pub const fn preserve_xattrs(&self) -> bool {
        self.preserve_xattrs
    }
}

#[cfg(all(unix, feature = "xattr"))]
impl LocalCopyOptions {
    /// Reports whether NFSv4 ACL preservation has been requested.
    #[must_use]
    pub const fn preserve_nfsv4_acls(&self) -> bool {
        self.preserve_nfsv4_acls
    }
}
