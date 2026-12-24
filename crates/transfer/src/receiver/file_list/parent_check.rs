//! The generator's parent-directory check on a list without INC_RECURSE.
//!
//! upstream: generator.c:1730-1752 recv_generator() - without INC_RECURSE every
//! entry's parent directory must itself be in the file list, or the list is
//! bad: "ABORTING due to invalid path from sender: %s/%s" and
//! `exit_cleanup(RERR_PROTOCOL)`. The top-level "." needs no parent (the
//! `*dn != '.' || dn[1]` guard). Under `--delete-missing-args` a missing-arg
//! entry (mode 0) may name a parent the list lacks: that is reported with
//! "WARNING: parent dir is absent in the file list: %s" and allowed, and a
//! parent that is itself a missing-arg entry counts as present. Under
//! INC_RECURSE the read-time check in `receive.rs` (flist.c:3227-3245) applies
//! instead.
//!
//! Deviation, on purpose: upstream runs the check as recv_generator() reaches
//! each entry, so when it aborts it has already run `--delete-before` and
//! created the directories that sort before the bad entry. This receiver
//! generates in passes, so the check runs once over the sorted list before
//! the first of them and aborts with the destination untouched.
//!
//! The one case the list cannot decide is an entry below a listed directory
//! the destination still lacks: upstream skips it when that directory's mkdir
//! fails or `--existing` skips it (`skip_dir`, generator.c:1685-1695, set at
//! :1798 and :1922), and aborts otherwise. Such an entry is deferred to the
//! directory pass, which decides it at its place in the list as upstream's
//! walk does ([`ReceiverContext::check_deferred_orphan`]).
//!
//! It skips what upstream's walk returns early for before the check:
//! `--list-only` (generator.c:1675-1681), a dry run into a destination it did
//! not create (generator.c:1716, `dry_run > 1`), an entry below a directory a
//! dry run found missing (generator.c:1883, `dry_missing_dir`), an entry the
//! daemon's filter
//! refuses (generator.c:1698-1712) and an entry below a listed directory that
//! filter refused (generator.c:1684-1695, `skip_dir`).

use std::cmp::Ordering;
use std::io;
use std::path::Path;
use std::sync::Arc;

use protocol::CompatibilityFlags;
use protocol::flist::{
    FileEntry, compare_file_entries, compare_file_entries_pre29, flist_find_name,
};

use super::strip_leading_slashes;
use crate::receiver::ReceiverContext;
use crate::receiver::daemon_filter::DaemonFilterGate;
use crate::receiver::dest_root::DestRoot;
use crate::receiver::directory::FailedDirectories;

impl ReceiverContext {
    /// Aborts when an entry's parent directory is not in the file list.
    ///
    /// Each entry costs one comparison of its parent against the previous
    /// entry's; the list is searched (`O(log n)`) only when the parent
    /// changes, as upstream caches `parent_dirname`. Nothing is allocated
    /// unless the list is refused, a warning is sent or an entry is deferred.
    ///
    /// Returns the indices of the entries deferred to the directory pass: an
    /// entry whose missing parent sits below a listed directory the
    /// destination does not hold as a directory, which only that directory's
    /// mkdir or `--existing` can decide.
    ///
    /// # Errors
    ///
    /// A generator-raised [`protocol::ProtocolViolation`] (exit 2) naming the
    /// entry, or the writer's error when the `--delete-missing-args` warning
    /// cannot be sent.
    pub(in crate::receiver) fn abort_on_entry_without_parent<W>(
        &self,
        dest_dir: &Path,
        writer: &mut W,
    ) -> io::Result<Vec<usize>>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::INC_RECURSE));
        if inc_recurse || self.config.flags.list_only || self.dest_root == DestRoot::DryRunAbsent {
            return Ok(Vec::new());
        }
        let pre29 = self.protocol.as_u8() < 29;
        let list = self.file_list.live();
        // Upstream searches `cur_flist->sorted`. Under `--iconv` this list
        // stays in wire order (receive.rs), so search a sorted view of it.
        let sorted_view: Option<Vec<&FileEntry>> = self.iconv_reorder_suppressed().then(|| {
            let mut view: Vec<&FileEntry> = list.iter().filter(|e| e.is_active()).collect();
            view.sort_by(|a, b| sort_order(a, b, pre29));
            view
        });
        // upstream: flist.c:3319, flist.c:3662-3674 - a `--relative` list is
        // sorted with its leading slashes in place and searched after they are
        // stripped. A list that mixes absolute and relative operands is then
        // out of order for the search, so a miss there is settled by a scan.
        let relative = self.config.flags.relative;
        let find = |name: &Path| match &sorted_view {
            Some(view) => flist_find_name(view, name, pre29),
            None => {
                let found = flist_find_name(list, name, pre29);
                if found.is_none() && relative {
                    find_unsorted(list, name)
                } else {
                    found
                }
            }
        };
        let delete_missing_args = self.config.file_selection.delete_missing_args;
        let mut daemon_filters = self.daemon_filter_gate(dest_dir)?;
        // The previous entry's interned dirname, its stripped form and what
        // the lookup found. Entries of one directory share the dirname `Arc`,
        // so the common case costs one pointer compare (upstream compares the
        // `parent_dirname` pointer first, generator.c:1731).
        let mut parent: Option<(&Arc<Path>, &Path, Option<&FileEntry>)> = None;
        // upstream: generator.c:1716 and :1883 - under --dry-run a directory
        // missing from the destination becomes `dry_missing_dir`, and entries
        // below it skip the check until the walk leaves it (:1730).
        let dry_run = self.config.flags.dry_run;
        let implied_dirs_missing = self.config.flags.relative
            && self.config.flags.no_implied_dirs
            && self.protocol.as_u8() < 30;
        let mut dry_missing: Option<&FileEntry> = None;
        let mut deferred = Vec::new();
        for (idx, entry) in self.file_list.iter_indexed().filter(|(_, e)| e.is_active()) {
            if dry_run {
                if dry_missing.is_some_and(|dir| is_below(entry, dir, implied_dirs_missing)) {
                    parent = None;
                    continue;
                }
                dry_missing = (entry.is_dir()
                    && dest_dir.join(entry.path()).symlink_metadata().is_err())
                .then_some(entry);
            }
            let dirname = entry.dirname();
            let (dn, found) = match parent {
                // upstream: generator.c:1731 - `parent_dirname != dn` compares the
                // pointer before strcmp().
                Some((cached, dn, found)) if Arc::ptr_eq(cached, dirname) => {
                    if found.is_some_and(FileEntry::is_dir) {
                        continue;
                    }
                    (dn, found)
                }
                _ => {
                    let dn = strip_leading_slashes(dirname);
                    let found = match parent {
                        Some((_, cached, found)) if cached.as_os_str() == dn.as_os_str() => found,
                        _ if dn.as_os_str().is_empty() || dn.as_os_str() == "." => None,
                        _ => find(dn),
                    };
                    parent = Some((dirname, dn, found));
                    (dn, found)
                }
            };
            if dn.as_os_str().is_empty() || dn.as_os_str() == "." {
                continue;
            }
            let missing_arg = delete_missing_args && entry.mode() == 0;
            if found.is_some_and(|f| f.is_dir() || (missing_arg && f.mode() == 0)) {
                continue;
            }
            if let Some(filters) = daemon_filters.as_mut()
                && daemon_skips(filters, entry, &find)?
            {
                continue;
            }
            if missing_arg && found.is_none() {
                self.emit_error_line(
                    writer,
                    &format!(
                        "WARNING: parent dir is absent in the file list: {}\n",
                        dn.display()
                    ),
                )?;
                continue;
            }
            if !self.config.flags.skip_dest_writes()
                && self.listed_ancestor_needs_making(dn, dest_dir, &find)
            {
                deferred.push(idx);
                continue;
            }
            return Err(invalid_path(dn, entry));
        }
        Ok(deferred)
    }

    /// Decides an entry [`abort_on_entry_without_parent`] deferred, once the
    /// directory pass has reached it.
    ///
    /// upstream: generator.c:1685-1695 - an entry below `skip_dir` (a directory
    /// whose mkdir failed, :1922, or that `--existing` skipped, :1798) returns
    /// before the parent check; any other entry still meets it.
    ///
    /// # Errors
    ///
    /// The same generator-raised [`protocol::ProtocolViolation`] the check
    /// raises before generating.
    ///
    /// [`abort_on_entry_without_parent`]: Self::abort_on_entry_without_parent
    pub(in crate::receiver) fn check_deferred_orphan(
        &self,
        idx: usize,
        failed_dirs: &FailedDirectories,
    ) -> io::Result<()> {
        let Some(entry) = self.file_list.get(idx) else {
            return Ok(());
        };
        let path = entry.path();
        if failed_dirs.failed_ancestor(path).is_some() || failed_dirs.is_missing_or_below(path) {
            return Ok(());
        }
        Err(invalid_path(strip_leading_slashes(entry.dirname()), entry))
    }

    /// Whether a listed directory above `dn` is not yet a directory at the
    /// destination, so its mkdir (or `--existing`) still decides the subtree.
    /// An existing directory is never `skip_dir` (generator.c:1793-1800,
    /// :1897-1924 act only on a missing or non-directory destination).
    fn listed_ancestor_needs_making<'a>(
        &self,
        dn: &Path,
        dest_dir: &Path,
        find: &impl Fn(&Path) -> Option<&'a FileEntry>,
    ) -> bool {
        // upstream: generator.c:1782 gen_entry_stat() follows a symlink to a
        // directory only under --keep-dirlinks.
        let follow = self.config.flags.keep_dirlinks;
        dn.ancestors()
            .skip(1)
            .take_while(|a| !a.as_os_str().is_empty() && a.as_os_str() != ".")
            .any(|a| {
                find(a).is_some_and(FileEntry::is_dir) && {
                    let target = dest_dir.join(a);
                    let meta = if follow {
                        target.metadata()
                    } else {
                        target.symlink_metadata()
                    };
                    !meta.is_ok_and(|m| m.is_dir())
                }
            })
    }
}

/// upstream: generator.c:1750-1752 - the cause line, raised by the generator.
fn invalid_path(dn: &Path, entry: &FileEntry) -> io::Error {
    let basename = Path::new(entry.path().file_name().unwrap_or_default());
    protocol::generator_protocol_violation(format!(
        "ABORTING due to invalid path from sender: {}/{}",
        dn.display(),
        basename.display()
    ))
}

/// Whether upstream's walk returns before the parent check: the daemon's
/// filter refuses the entry (generator.c:1698-1712), or a listed directory
/// above it was refused, so `skip_dir` covers it (generator.c:1684-1695).
fn daemon_skips<'a>(
    filters: &mut DaemonFilterGate,
    entry: &FileEntry,
    find: &impl Fn(&Path) -> Option<&'a FileEntry>,
) -> io::Result<bool> {
    let name = entry.path();
    if !filters.allows(name, entry.is_dir())? {
        return Ok(true);
    }
    for ancestor in name
        .ancestors()
        .skip(1)
        .take_while(|a| !a.as_os_str().is_empty())
    {
        if find(ancestor).is_some_and(FileEntry::is_dir) && !filters.allows(ancestor, true)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// upstream: generator.c:1403 `is_below()` - deeper than `dir`, and when
/// implied directories are missing (`-R --no-implied-dirs` below protocol 30)
/// also under its name.
fn is_below(entry: &FileEntry, dir: &FileEntry, implied_dirs_missing: bool) -> bool {
    let (name, dir_name) = (entry.name_bytes(), dir.name_bytes());
    depth(&name) > depth(&dir_name)
        && (!implied_dirs_missing
            || name
                .strip_prefix(&dir_name[..])
                .is_some_and(|rest| rest.first() == Some(&b'/')))
}

/// upstream: `F_DEPTH` - the number of path components. Only the relative
/// depth of two listed names is compared, so the top-level "." needs no case
/// of its own: it is never missing on a dry run that reaches this walk.
fn depth(name: &[u8]) -> usize {
    name.iter().filter(|&&b| b == b'/').count() + 1
}

/// Finds the entry named `name` without relying on the list's order, looking
/// for a non-directory first and then a directory as `flist_find_name` does.
fn find_unsorted<'a>(list: &'a [FileEntry], name: &Path) -> Option<&'a FileEntry> {
    let mut directory = None;
    for entry in list {
        if entry.is_active() && entry.path().as_path() == name {
            if !entry.is_dir() {
                return Some(entry);
            }
            directory = directory.or(Some(entry));
        }
    }
    directory
}

/// The order the receiver sorts its list in (flist.c:3814 `f_name_cmp`).
fn sort_order(a: &FileEntry, b: &FileEntry, pre29: bool) -> Ordering {
    if pre29 {
        compare_file_entries_pre29(a, b)
    } else {
        compare_file_entries(a, b)
    }
}
