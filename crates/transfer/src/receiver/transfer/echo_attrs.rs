//! The receiver half's handling of a sender echo that is not a transfer.
//!
//! upstream: receiver.c:986-997 - after `read_ndx_and_attrs()` the receiver
//! reads the full xattr values the generator asked for and, for an item that
//! is not transferred, runs `set_file_attrs()` again so those values land.

use std::io;
use std::path::{Path, PathBuf};

use metadata::{AttrsFlags, MetadataOptions, apply_metadata_with_attrs_flags};
use protocol::flist::FileEntry;

use crate::full_fname::{FullFnamePaths, full_fname_dot_entry, full_fname_path};
use crate::generator::ItemFlags;
use crate::receiver::ReceiverContext;
use crate::receiver::transfer::candidates::dest_mtime;
use crate::receiver::wire::SenderAttrs;

/// upstream: receiver.c:996 - `BITS_SET(iflags, ITEM_XNAME_FOLLOWS|ITEM_LOCAL_CHANGE)`,
/// a hard-link row, whose attributes its leader already carries.
const HARD_LINK_ROW: u32 = ItemFlags::ITEM_XNAME_FOLLOWS | ItemFlags::ITEM_LOCAL_CHANGE;

/// Reports whether upstream's receiver re-runs `set_file_attrs()` for an echo
/// carrying these item flags.
///
/// upstream: receiver.c:993-997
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
    /// - `receiver.c:987-989` - `recv_xattr_request(file, f_in)`
    /// - `receiver.c:995-997` - `set_file_attrs(fname, file, NULL, fname, 0)`
    /// - `rsync.c:740` - `set_xattr()` precedes the times, owner and mode steps
    /// - `rsync.c:532` - a dry run leaves `set_file_attrs()` at once
    /// - `syscall.c:1233` - under `--list-only` each write of that step is refused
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
            || flags.skip_dest_writes()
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

    /// Reports the attribute steps that rsync 3.5.2 attempts for a
    /// non-transfer row under `--list-only`, without attempting them.
    ///
    /// A listing run has a destination of its own only in name: the row's path
    /// is taken from the working directory, and every write is refused there
    /// with `EROFS`. Setting an xattr or an ACL fails without a line.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:995-997` - the step runs, since `--list-only` leaves
    ///   `do_xfers` set, and follows the row's own line (`:994`)
    /// - `rsync.c:535-552`, `:668-848` - `set_file_attrs()`, in this order;
    ///   the first step that fails with a line ends it
    /// - `xattrs.c:1332` - `set_stat_xattr()`, whose failure does not
    /// - `syscall.c:1233` - `RETURN_ERROR_IF_RO_OR_LO`
    pub(in crate::receiver) fn report_refused_echo_attrs<W>(
        &self,
        writer: &mut W,
        entry: &FileEntry,
        attrs: &SenderAttrs,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let flags = &self.config.flags;
        if !flags.list_only
            || flags.dry_run
            || !flags.xattrs
            || !echo_sets_attrs(u32::from(attrs.iflags))
        {
            return Ok(());
        }
        let name = if entry.path().as_os_str() == "." {
            full_fname_dot_entry(Path::new(""), FullFnamePaths::non_daemon())
        } else {
            full_fname_path(entry.path(), FullFnamePaths::non_daemon())
        };
        let lines: Vec<String> = match std::fs::symlink_metadata(entry.path()) {
            Ok(meta) => self
                .refused_attr_steps(entry, &meta.into())
                .into_iter()
                .map(|step| step.line(&name))
                .collect(),
            Err(error) => vec![format!(
                "stat {name} failed: {}",
                logging::upstream_errno_text(&error)
            )],
        };
        for line in lines {
            self.emit_error_xfer_line(
                writer,
                format!("rsync: [{}] {line}\n", crate::role_trailer::RECEIVER),
            )?;
        }
        Ok(())
    }

    /// The steps of `set_file_attrs()` that would report a refused write for
    /// `entry` over what stands at its name.
    fn refused_attr_steps(
        &self,
        entry: &FileEntry,
        found: &fast_io::EntryMetadata,
    ) -> Vec<RefusedStep> {
        let flags = &self.config.flags;
        let mut steps = Vec::new();
        #[cfg(unix)]
        let am_root = self.config.am_root();
        #[cfg(unix)]
        if am_root.is_fake() {
            steps.push(RefusedStep::FakeStat);
        } else {
            let new_owner = am_root.is_privileged()
                && flags.owner
                && entry.uid().is_some_and(|uid| uid != found.uid());
            let new_group = flags.group
                && entry.gid().is_some_and(|gid| {
                    gid != found.gid() && metadata::group_is_settable(gid, am_root.is_privileged())
                });
            if new_owner || new_group {
                steps.push(if new_owner {
                    RefusedStep::Chown
                } else {
                    RefusedStep::Chgrp
                });
                return steps;
            }
        }

        let window = self.config.file_selection.modify_window;
        let times_kept = (found.is_dir() && self.config.effective_omit_dir_times())
            || (found.file_type().is_symlink() && flags.omit_link_times);
        let (mtime, mtime_nsec) = dest_mtime(found);
        let new_mtime =
            flags.times && !window.same_time(entry.mtime(), entry.mtime_nsec(), mtime, mtime_nsec);
        #[cfg(unix)]
        let new_atime = flags.atimes
            && !found.is_dir()
            && !window.same_time(found.atime(), 0, entry.atime(), 0);
        #[cfg(not(unix))]
        let new_atime = false;
        if !times_kept && (new_mtime || new_atime) {
            steps.push(RefusedStep::Times);
            return steps;
        }

        #[cfg(unix)]
        if !am_root.is_fake() {
            const CHMOD_BITS: u32 = 0o7777;
            const S_ISGID: u32 = 0o2000;
            let mut mode = entry.mode();
            // upstream: rsync.c:640-653 - a directory keeps its setgid bit
            // when the modes are not preserved.
            if !flags.perms && entry.is_dir() {
                mode |= found.mode() & S_ISGID;
            }
            if (mode ^ found.mode()) & CHMOD_BITS != 0 {
                steps.push(RefusedStep::Permissions);
            }
        }
        steps
    }
}

/// `strerror(EROFS)` and its number, as `rsyserr()` appends them.
const READ_ONLY: &str = "Read-only file system (30)";

/// A step of `set_file_attrs()` that prints a line when its write is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefusedStep {
    /// upstream: rsync.c:694-696, when the owner changes.
    #[cfg(unix)]
    Chown,
    /// upstream: rsync.c:694-696, when only the group changes.
    #[cfg(unix)]
    Chgrp,
    /// upstream: xattrs.c:1332-1336, which refuses before it compares.
    #[cfg(unix)]
    FakeStat,
    /// upstream: rsync.c:809
    Times,
    /// upstream: rsync.c:843-844
    #[cfg(unix)]
    Permissions,
}

impl RefusedStep {
    /// The step's line for the quoted full `name`.
    fn line(self, name: &str) -> String {
        match self {
            #[cfg(unix)]
            Self::Chown => format!("chown {name} failed: {READ_ONLY}"),
            #[cfg(unix)]
            Self::Chgrp => format!("chgrp {name} failed: {READ_ONLY}"),
            #[cfg(unix)]
            Self::FakeStat => {
                format!("failed to write xattr user.rsync.%stat for {name}: {READ_ONLY}")
            }
            Self::Times => format!("failed to set times on {name}: {READ_ONLY}"),
            #[cfg(unix)]
            Self::Permissions => format!("failed to set permissions on {name}: {READ_ONLY}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// upstream: receiver.c:993-997 - only an xattr report on an item that is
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
