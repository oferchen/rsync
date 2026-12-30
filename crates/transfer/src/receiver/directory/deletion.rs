//! Extraneous file deletion at the destination.
//!
//! Implements `--delete` scanning: groups file list entries by parent directory,
//! scans destination directories for entries absent from the source list, and
//! removes them. Parallel scanning via `map_blocking` when directory count
//! exceeds threshold. Respects `--max-delete` via an atomic counter shared
//! across workers, and `FilterChain::allows_deletion()` for protect/risk rules.
//!
//! SEC-1.q2: when the receiver carries a [`fast_io::DirSandbox`], the scan
//! and removal syscalls route through the `*_via_sandbox_or_fallback`
//! helpers so a TOCTOU symlink swap on a top-level entry cannot redirect
//! the listing or the unlink to an attacker-chosen inode. Multi-component
//! relative paths take the documented path-based fallback (see
//! `crates/fast_io/src/dir_sandbox/at_syscalls/lstat.rs::single_component_leaf`).

use std::cmp::Ordering;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use logging::{debug_log, info_log};
use metadata::MetadataOptions;
use protocol::flist::{FileEntry, compare_file_entries};
use protocol::stats::DeleteStats;

use super::delete_failure::{DeleteFailure, DeleteNotice, DeleteStep, DeleteVerdict, classify};
use super::normalize_filename_for_compare;
use crate::receiver::ReceiverContext;
use crate::receiver::daemon_filter::parent_rules_error;

/// What the sweep of one directory did. A sweep that was stopped still reports
/// the entries it had deleted by then.
struct SweptDir {
    stats: DeleteStats,
    entries: Vec<DeletedEntry>,
    notices: Vec<DeleteNotice>,
    /// Why the sweep ended before its last victim, which ends the run.
    stop: Option<io::Error>,
}

/// Upstream `MAXPATHLEN` (`rsync.h`): a deleted name is only sent as a
/// `MSG_DELETED` frame when `len < MAXPATHLEN` (`log.c:1194`); longer names fall
/// back to the local render path.
const MAXPATHLEN: usize = 4096;

/// Routes one deletion notification the way upstream `log_delete()` does.
///
/// A server generator (`server_mode`, i.e. `am_server`) at protocol >= 29 sends
/// the raw name to the client as a `MSG_DELETED` frame and prints nothing
/// locally; the client formats and gates the `deleting`/`*deleting` line. Every
/// other side (a local or client-side receiver) renders directly, exactly as
/// before.
///
/// # Upstream Reference
///
/// - `log.c:1172-1205` - `log_delete()`: `am_server && protocol_version >= 29 &&
///   len < MAXPATHLEN` emits `send_msg(MSG_DELETED, fname, len, ...)`, otherwise
///   `log_formatted(FCLIENT, "deleting %n" | stdout_format, ...)`.
/// - `log.c:1198-1199` - a directory bumps `len` to include its trailing NUL.
fn emit_delete_notification<W: crate::writer::MsgInfoSender + ?Sized>(
    writer: &mut W,
    rel: &Path,
    is_dir: bool,
    server_mode: bool,
    protocol: u8,
    emit_itemize: bool,
) {
    if server_mode && protocol >= 29 {
        let name = path_wire_bytes(rel);
        if name.len() < MAXPATHLEN {
            // upstream: log.c:1147-1148 - a directory carries a trailing NUL so
            // the reader (io.c:1751) can distinguish it from a regular file.
            let mut payload = name;
            if is_dir {
                payload.push(0);
            }
            let _ = writer.send_msg_deleted(&payload);
            return;
        }
    }
    // upstream: log.c:1148-1154 - a local/client receiver renders exactly ONE
    // FCLIENT line via log_formatted(): the itemized "%i %n" form when
    // --itemize-changes is active (stdout_format_has_o_or_i), otherwise the
    // plain "deleting %n". The two forms are mutually exclusive, never both.
    // `%n` (log.c:945-953) appends a trailing slash for a directory, so both
    // forms carry the same slash.
    if emit_itemize {
        let line = if is_dir {
            format!("*deleting   {}/\n", rel.display())
        } else {
            format!("*deleting   {}\n", rel.display())
        };
        // upstream: log.c:rwrite() - only a server frames FCLIENT text as
        // MSG_INFO; a client receiver (pull) writes it to its own stdout. Its
        // writer leads to the remote sender, which never reads MSG_INFO.
        if server_mode {
            let _ = writer.send_msg_info(line.as_bytes());
        } else {
            logging::emit_line(logging::LogCode::Info, line.as_bytes());
        }
    } else if is_dir {
        info_log!(Del, 1, "deleting {}/", rel.display());
    } else {
        info_log!(Del, 1, "deleting {}", rel.display());
    }
}

/// Tracks queued `MSG_DELETED` payload bytes against `--max-alloc` on the
/// server receiver, matching upstream `io.c:send_msg(MSG_DELETED, ...)`.
struct MsgDeletedBudget {
    used: usize,
    limit: usize,
}

impl MsgDeletedBudget {
    fn new() -> Self {
        Self {
            used: 0,
            limit: protocol::effective_max_alloc(),
        }
    }

    fn emit<W: crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        writer: &mut W,
        rel: &Path,
        is_dir: bool,
        server_mode: bool,
        protocol: u8,
        emit_itemize: bool,
        suppress_msg_deleted: bool,
    ) -> io::Result<()> {
        if server_mode && protocol >= 29 {
            if suppress_msg_deleted {
                return Ok(());
            }
            let name_len = path_wire_bytes(rel).len();
            if name_len < MAXPATHLEN {
                let entry_bytes = name_len + usize::from(is_dir) + 4;
                let next = self.used.saturating_add(entry_bytes);
                if next >= self.limit {
                    return Err(protocol::malloc_failure(max_alloc_refusal(self.limit)));
                }
                self.used = next;
            }
        }
        emit_delete_notification(writer, rel, is_dir, server_mode, protocol, emit_itemize);
        Ok(())
    }
}

/// The line upstream prints when growing the `MSG_DELETED` queue would exceed
/// `--max-alloc`.
///
/// upstream: io.c:1206 `send_msg()` grows `iobuf.msg` through
/// `realloc_xbuf()` (ifuncs.h:30), whose `my_alloc()` refusal (util2.c:78)
/// names that site and `who_am_i()`: the delete pass runs in the generator.
fn max_alloc_refusal(limit: usize) -> String {
    format!(
        "[{}] exceeded --max-alloc={limit} setting (file=ifuncs.h, line=30)",
        crate::role_trailer::GENERATOR
    )
}
/// Returns the on-the-wire bytes of a deletion-root-relative name, matching the
/// raw `fname` upstream passes to `send_msg(MSG_DELETED, ...)` (`log.c:1149`).
pub(in crate::receiver) fn path_wire_bytes(rel: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        rel.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        rel.to_string_lossy().into_owned().into_bytes()
    }
}

/// A single deleted destination entry carried out of the parallel scan
/// workers so its `deleting`/`*deleting` line can be emitted in upstream's
/// deterministic per-directory sorted order rather than the hash-random
/// order the `HashMap`-keyed scan set would otherwise produce.
#[derive(Debug)]
pub(in crate::receiver) struct DeletedEntry {
    /// Path relative to the deletion root, as printed by upstream
    /// `log_delete()` (top-level entries are bare names, not `./name`).
    rel: PathBuf,
    /// Whether the entry is a directory. Directories sort after files at a
    /// given level (upstream `t_PATH`) and print with a trailing slash.
    is_dir: bool,
    /// Whether the entry is a symlink. Carried so the deferred `--delete-delay`
    /// executor can classify the removal into `DeleteStats.symlinks`, matching
    /// the inline per-type counting the immediate pass performs from `read_dir`.
    is_symlink: bool,
    /// The entry's `st_mode` as the daemon log renders it (see [`victim_mode`]).
    mode: u32,
    /// What became of the entry. Only a removed entry is itemized and counted;
    /// the others are reported in its place, in the same order.
    removal: Removal,
}

/// What became of one delete victim.
#[derive(Debug)]
enum Removal {
    /// Removed, or recorded for a later `--delete-delay` removal.
    Removed,
    /// A directory kept because something inside it could not be removed.
    NotEmpty,
    /// The removal failed; reported as `delete_item()` reports it.
    Failed(DeleteFailure),
}

impl Removal {
    /// Maps a removal result onto upstream's `delete_item()` outcome, or
    /// `None` for a victim that was already gone: upstream counts `ENOENT` as
    /// success but neither logs nor counts the entry (delete.c:350, :377-378).
    fn of(result: Result<(), DeleteFailure>) -> Option<Self> {
        let Err(failure) = result else {
            return Some(Self::Removed);
        };
        match classify(&failure) {
            DeleteVerdict::Vanished => None,
            DeleteVerdict::NotEmpty => Some(Self::NotEmpty),
            DeleteVerdict::Failed => Some(Self::Failed(failure)),
        }
    }

    const fn is_removed(&self) -> bool {
        matches!(self, Self::Removed)
    }
}

/// Adds one removed entry to the per-type deletion counters.
///
/// upstream: delete.c:352-364 - `stats.deleted_*` per removed type.
fn count_deletion(stats: &mut DeleteStats, is_dir: bool, is_symlink: bool) {
    if is_dir {
        stats.dirs += 1;
    } else if is_symlink {
        stats.symlinks += 1;
    } else {
        stats.files += 1;
    }
}

impl DeletedEntry {
    /// Whether the entry was removed rather than kept or failed.
    pub(in crate::receiver) const fn is_removed(&self) -> bool {
        self.removal.is_removed()
    }

    /// Deletion-root-relative path of the entry.
    pub(in crate::receiver) fn rel(&self) -> &Path {
        &self.rel
    }

    /// The `st_mode` handed to upstream's `log_delete()`.
    pub(in crate::receiver) const fn mode(&self) -> u32 {
        self.mode
    }
}

/// Returns the `st_mode` upstream passes to `log_delete()` for a doomed entry.
///
/// upstream: generator.c:delete_in_dir() and delete.c:delete_dir_contents()
/// hand `delete_item()` the dirlist entry's `F_MODE`, the full `lstat` mode,
/// which the daemon log renders as `%B`. The stat is only paid for when a
/// daemon log will render it (`capture`); otherwise, and when the entry can no
/// longer be stat'ed, the type bits the directory listing already carries
/// stand in.
fn victim_mode(
    capture: bool,
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    rel: &Path,
    path: &Path,
    is_dir: bool,
    is_symlink: bool,
) -> u32 {
    let type_bits = if is_dir {
        0o040_000
    } else if is_symlink {
        0o120_000
    } else {
        0o100_000
    };
    if !capture {
        return type_bits;
    }
    #[cfg(unix)]
    {
        fast_io::lstat_via_sandbox_or_fallback(sandbox, dest_dir, rel, path)
            .map_or(type_bits, |meta| meta.mode())
    }
    #[cfg(not(unix))]
    {
        let _ = (dest_dir, rel, path);
        type_bits
    }
}

/// Orders deleted entries to match upstream's observable delete stream.
///
/// Upstream's generator walks the file list ascending by `f_name_cmp` and
/// calls `generator.c:delete_in_dir()` once per scanned directory in that
/// order. Each `delete_in_dir()` scans its directory's dirlist - sorted
/// ascending by `f_name_cmp` (files before dirs at a given level) - and
/// iterates it in reverse (`for (j = dirlist->used; j--; )`). An extraneous
/// subdirectory is removed by `delete.c:delete_item()`, which recurses through
/// `delete_dir_contents()` and logs every descendant (in the same
/// reverse-dirlist order) *before* the directory's own `rmdir`/`log_delete`.
/// The observable stream is therefore a depth-first, post-order walk:
///
/// - scanned directories in ascending `f_name_cmp` order,
/// - within each, entries in descending `f_name_cmp` order,
/// - each extraneous directory expanded to its recorded descendants (same
///   rules, recursively) immediately before the directory's own line.
///
/// The parallel scan records a flat, unordered set (each doomed directory plus
/// every descendant enumerated in `record_doomed_dir_descendants`). This
/// reconstructs the tree from the recorded rel paths (a subtree root is an
/// entry whose parent is a scanned directory, absent from the set; a descendant
/// is an entry whose parent is itself a recorded doomed directory) and emits it
/// in the depth-first order above, so the result is upstream-matching
/// regardless of the parallel scan/unlink order.
///
/// # Upstream Reference
///
/// - `generator.c:delete_in_dir()` - sorted dirlist, reverse iteration
/// - `delete.c:183-246 delete_dir_contents()` - recurse into a doomed dir,
///   logging each descendant before the enclosing directory
/// - `generator.c:3339` generate_files loop - one delete_in_dir() per
///   directory, in ascending file-list order
/// - `flist.c:fsort()` / `f_name_cmp()` - the ascending comparator
fn order_deletions_upstream(entries: Vec<DeletedEntry>) -> Vec<DeletedEntry> {
    use std::collections::{BTreeMap, HashMap, HashSet};

    if entries.len() < 2 {
        return entries;
    }

    // Every recorded rel path, so a descendant recorded during a recursive
    // directory removal (parent in the set) can be told apart from a subtree
    // root (parent is a scanned directory, absent from the set).
    let deleted: HashSet<PathBuf> = entries.iter().map(|e| e.rel.clone()).collect();

    let nodes = entries;
    // A BTreeMap keyed on the f_name_cmp order of the scanned (parent)
    // directory keeps the subtree roots in the ascending order upstream's
    // generator visits them; children_of maps a doomed directory to the
    // descendants recorded under it.
    let mut children_of: HashMap<PathBuf, Vec<usize>> = HashMap::new();
    let mut roots: BTreeMap<DirKey, Vec<usize>> = BTreeMap::new();
    for (i, e) in nodes.iter().enumerate() {
        let parent = e.rel.parent().map_or_default(Path::to_path_buf);
        if deleted.contains(&parent) {
            children_of.entry(parent).or_default().push(i);
        } else {
            roots.entry(DirKey(parent)).or_default().push(i);
        }
    }

    let mut order: Vec<usize> = Vec::with_capacity(nodes.len());
    for (_scan_dir, mut group) in roots {
        sort_reverse_dirlist(&mut group, &nodes);
        for idx in group {
            push_post_order(idx, &nodes, &children_of, &mut order);
        }
    }

    let mut slots: Vec<Option<DeletedEntry>> = nodes.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|i| slots[i].take().expect("each index is visited exactly once"))
        .collect()
}

/// Sorts entry indices into upstream's reverse-dirlist order: ascending
/// `f_name_cmp` (files before dirs at a level) then reversed, so a directory's
/// siblings are visited highest-first, matching `delete_in_dir()` iterating its
/// sorted dirlist with `for (j = dirlist->used; j--; )`.
fn sort_reverse_dirlist(idxs: &mut [usize], nodes: &[DeletedEntry]) {
    let mut keyed: Vec<(FileEntry, usize)> = idxs
        .iter()
        .map(|&i| (make_entry(&nodes[i].rel, nodes[i].is_dir), i))
        .collect();
    keyed.sort_by(|a, b| compare_file_entries(&a.0, &b.0));
    for (slot, (_, i)) in idxs.iter_mut().zip(keyed.into_iter().rev()) {
        *slot = i;
    }
}

/// Puts `items` in upstream's reverse-dirlist order: ascending `f_name_cmp`,
/// then reversed, as `delete_in_dir()` walks its sorted dirlist from the end.
///
/// Each item's comparison entry is built once, not twice per comparison, so a
/// large directory costs one allocation per entry rather than per comparison.
///
/// upstream: generator.c:390-394.
fn sort_reverse_dirlist_by<T>(items: &mut Vec<T>, key: impl Fn(&T) -> (&Path, bool)) {
    let mut keyed: Vec<(FileEntry, T)> = items
        .drain(..)
        .map(|item| {
            let (path, is_dir) = key(&item);
            (make_entry(path, is_dir), item)
        })
        .collect();
    keyed.sort_by(|a, b| compare_file_entries(&a.0, &b.0));
    items.extend(keyed.into_iter().rev().map(|(_, item)| item));
}

/// Appends one entry and its subtree in upstream emission order: a directory's
/// recorded descendants (reverse-dirlist order, recursively) come out before
/// the directory itself, mirroring `delete.c:delete_dir_contents()` which logs
/// each child via `delete_item()` before the enclosing directory's own line.
fn push_post_order(
    idx: usize,
    nodes: &[DeletedEntry],
    children_of: &std::collections::HashMap<PathBuf, Vec<usize>>,
    out: &mut Vec<usize>,
) {
    if let Some(children) = children_of.get(&nodes[idx].rel) {
        let mut children = children.clone();
        sort_reverse_dirlist(&mut children, nodes);
        for child in children {
            push_post_order(child, nodes, children_of, out);
        }
    }
    out.push(idx);
}

/// One extraneous entry the planning phase of the parallel delete pass chose,
/// with everything the removal phase needs to delete and report it.
struct PlannedVictim {
    rel: PathBuf,
    path: PathBuf,
    is_dir: bool,
    is_symlink: bool,
    mode: u32,
    /// Whether the entry may go whole: false when a descendant was kept or
    /// could not be listed.
    emptied: bool,
    /// The doomed directory's recorded descendants (empty for a non-directory).
    subtree: Vec<DeletedEntry>,
}

/// What the planning phase decided for one destination directory.
#[derive(Default)]
struct DirPlan {
    victims: Vec<PlannedVictim>,
    /// Why the directory itself could not be listed. Such a plan has no victims.
    unlisted: Option<DeleteNotice>,
    /// Notices from below the doomed entries, in the order upstream's walk
    /// would print them.
    notices: Vec<DeleteNotice>,
}

impl DirPlan {
    /// Whether some listing in this directory failed, which raises
    /// IOERR_GENERAL and so ends deletion for every later directory.
    ///
    /// upstream: flist.c:2461 `io_error |= IOERR_GENERAL`.
    fn list_failed(&self) -> bool {
        self.unlisted
            .iter()
            .chain(&self.notices)
            .any(|notice| matches!(notice, DeleteNotice::ListFailed { .. }))
    }
}

/// The plans of the directories that take part in the sweep: neither passed over
/// (`Ok(None)`) nor below one that was. `planned` is in ascending path order, so
/// a directory's descendants follow it directly. What went wrong below a
/// passed-over name goes with it: nothing there is swept.
///
/// Behind a symlink such a descendant is a directory of another name, whose own
/// rules protect its files. This is a deliberate difference from rsync 3.5.2
/// (docs/differences-from-rsync-3.5.2.md).
fn plans_beside_passed_over(
    planned: Vec<(PathBuf, io::Result<Option<DirPlan>>)>,
) -> Vec<io::Result<DirPlan>> {
    let mut passed_over: Option<PathBuf> = None;
    let mut plans = Vec::with_capacity(planned.len());
    for (dir, plan) in planned {
        if is_below(&dir, passed_over.as_deref()) {
            continue;
        }
        match plan.transpose() {
            Some(plan) => plans.push(plan),
            None => passed_over = Some(dir),
        }
    }
    plans
}

/// Whether `dir` lies below the directory last passed over.
fn is_below(dir: &Path, passed_over: Option<&Path>) -> bool {
    passed_over.is_some_and(|parent| dir.starts_with(parent))
}

/// Records every descendant of a doomed directory as its own [`DeletedEntry`]
/// so the parallel delete pass itemizes each removed child, not just the
/// directory. Read-only: the caller performs the actual (wholesale) removal.
/// Entries may be pushed in any order - [`order_deletions_upstream`] re-derives
/// upstream's children-before-directory emission order from the rel paths.
///
/// # Upstream Reference
///
/// - `delete.c:183-246 delete_dir_contents()` - recurses into a doomed
///   directory; a subdirectory is expanded before it is itself deleted.
/// - `delete.c:350-353 delete_item()` -> `log.c:1172 log_delete()` - one
///   `deleting` line per removed entry.
/// - `delete.c:168-170` - get_dirlist() leaves out a child the filters
///   protect, which keeps its directory. `allows` is that check; such a child
///   is not recorded, and every directory it keeps is reported in `notices`.
/// - `flist.c:2453-2462` - a subdirectory that cannot be listed is reported
///   and kept; one that vanished is treated as empty.
///
/// Returns whether the subtree holds nothing the filters keep and could be
/// listed in full, so it may be removed wholesale.
///
/// # Errors
///
/// As [`DeletionFilter::enter`].
#[allow(clippy::too_many_arguments)]
fn record_doomed_dir_descendants(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    rel: &Path,
    path: &Path,
    links: DirLinks,
    capture_mode: bool,
    filter: &mut DeletionFilter<'_>,
    notices: &mut Vec<DeleteNotice>,
    out: &mut Vec<DeletedEntry>,
) -> io::Result<bool> {
    let children = match read_dir_children(
        #[cfg(unix)]
        sandbox,
        dest_dir,
        rel,
        path,
        links,
    ) {
        Ok(children) => children,
        Err(error) => match DeleteNotice::list_failed(path, error) {
            Some(notice) => {
                notices.push(notice);
                return Ok(false);
            }
            None => return Ok(true),
        },
    };
    let guard = filter.enter(path)?;
    let mut emptied = true;
    for (name, is_dir, is_symlink) in children {
        let child_rel = rel.join(&name);
        let child_path = path.join(&name);
        if !filter.allows(&child_rel, is_dir) {
            emptied = false;
            continue;
        }
        if is_dir
            && !is_symlink
            && !record_doomed_dir_descendants(
                #[cfg(unix)]
                sandbox,
                dest_dir,
                &child_rel,
                &child_path,
                links,
                capture_mode,
                filter,
                notices,
                out,
            )?
        {
            // upstream: delete.c:260-262 - named in the walk's own order,
            // after the victims below it and before the ones after it.
            out.push(DeletedEntry {
                rel: child_rel,
                is_dir,
                is_symlink,
                mode: 0,
                removal: Removal::NotEmpty,
            });
            emptied = false;
            continue;
        }
        let mode = victim_mode(
            capture_mode,
            #[cfg(unix)]
            sandbox,
            dest_dir,
            &child_rel,
            &child_path,
            is_dir,
            is_symlink,
        );
        out.push(DeletedEntry {
            rel: child_rel,
            is_dir,
            is_symlink,
            mode,
            removal: Removal::Removed,
        });
    }
    filter.leave(guard);
    Ok(emptied)
}

/// The deletion filter a doomed subtree is judged by.
///
/// upstream: delete.c:165 - delete_dir_contents() calls push_local_filters()
/// for each directory it empties, so that directory's own per-directory merge
/// files take part in judging its children. `PerDir` loads them on the way
/// down; `Flat` is a chain with no per-directory merge configs.
enum DeletionFilter<'a> {
    PerDir(&'a mut filters::FilterChain),
    Flat(&'a filters::FilterChain),
}

impl DeletionFilter<'_> {
    fn allows(&self, rel: &Path, is_dir: bool) -> bool {
        match self {
            Self::PerDir(chain) => chain.allows_deletion(rel, is_dir),
            Self::Flat(chain) => chain.allows_deletion(rel, is_dir),
        }
    }

    /// Loads `path`'s merge files. A merge file that cannot be read is
    /// skipped, as the transfer-side walk skips it.
    ///
    /// # Errors
    ///
    /// An error carrying a [`filters::PerDirMergeStop`], which ends the run.
    fn enter(&mut self, path: &Path) -> io::Result<Option<filters::DirFilterGuard>> {
        match self {
            Self::PerDir(chain) => chain.enter_unless_stopped(path),
            Self::Flat(_) => Ok(None),
        }
    }

    fn leave(&mut self, guard: Option<filters::DirFilterGuard>) {
        if let (Self::PerDir(chain), Some(guard)) = (self, guard) {
            chain.leave_directory(guard);
        }
    }
}

/// Backup policy passed to victim-removal helpers so doomed-directory
/// descendants are preserved under `--backup` before unlinking.
struct VictimBackupPolicy<'a> {
    enabled: bool,
    backup_dir: Option<&'a Path>,
    suffix: &'a str,
    metadata_opts: &'a MetadataOptions,
    backup_dir_cache: &'a engine::BackupDirCache,
}

fn remove_single_dir(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    rel: &Path,
    path: &Path,
) -> Result<(), DeleteFailure> {
    #[cfg(unix)]
    let result = fast_io::unlink_via_sandbox_or_fallback(
        sandbox,
        dest_dir,
        rel,
        path,
        fast_io::UnlinkFlags::Dir,
    );
    #[cfg(not(unix))]
    let result = {
        let _ = (dest_dir, rel);
        std::fs::remove_dir(path)
    };
    result.map_err(|error| DeleteFailure::new(DeleteStep::Rmdir, error))
}

/// Removes recorded victims deepest first, recording on each what became of
/// it, and drops the ones that were already gone.
///
/// A victim that could not be removed keeps every directory above it: those
/// are not attempted and come out as [`Removal::NotEmpty`], each named once,
/// as `delete_dir_contents()` names them. A failure never stops the walk.
///
/// `already_attempted` marks a second pass after a wholesale removal failed
/// part way: a victim missing by then was removed by that first attempt, so
/// it is recorded as removed instead of dropped.
///
/// upstream: delete.c:201-262 delete_dir_contents() deletes each listed child
/// through delete_item() and leaves (and names) a directory when anything in
/// it stayed.
fn remove_recorded_victims(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    victims: &mut Vec<DeletedEntry>,
    backup: &VictimBackupPolicy<'_>,
    already_attempted: bool,
) {
    let mut kept: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for mut victim in order_deletions_upstream(std::mem::take(victims)) {
        let pinned = matches!(victim.removal, Removal::NotEmpty) || kept.contains(&victim.rel);
        let removal = if victim.is_dir && pinned {
            Some(Removal::NotEmpty)
        } else {
            let path = dest_dir.join(&victim.rel);
            let result = if victim.is_dir {
                remove_single_dir(
                    #[cfg(unix)]
                    sandbox,
                    dest_dir,
                    &victim.rel,
                    &path,
                )
            } else {
                #[cfg(unix)]
                {
                    super::backup::remove_file_victim(
                        backup.enabled,
                        backup.backup_dir,
                        backup.suffix,
                        &path,
                        &victim.rel,
                        dest_dir,
                        sandbox,
                        backup.metadata_opts,
                        backup.backup_dir_cache,
                    )
                }
                #[cfg(not(unix))]
                {
                    super::backup::remove_file_victim(
                        backup.enabled,
                        backup.backup_dir,
                        backup.suffix,
                        &path,
                        dest_dir,
                        backup.metadata_opts,
                        backup.backup_dir_cache,
                    )
                }
            };
            Removal::of(result).or(already_attempted.then_some(Removal::Removed))
        };
        let Some(removal) = removal else {
            continue;
        };
        if !removal.is_removed() {
            kept.extend(victim.rel.ancestors().skip(1).map(Path::to_path_buf));
        }
        victim.removal = removal;
        victims.push(victim);
    }
}

/// Removes a doomed directory whose recorded descendants are all victims,
/// and returns what became of the directory itself (`None` if it was already
/// gone).
///
/// Without `--backup` the subtree goes in one anchored recursive removal. If
/// that fails, the victims are walked one by one so each failure is reported
/// on the entry that caused it. A subtree with a mounted folder on Windows is
/// walked one by one as well: the recursive removal would take the mount away,
/// the single one is refused. An entry that cannot be read may be a mount.
///
/// upstream: delete.c:282-298 - delete_item() empties the directory through
/// delete_dir_contents() and removes it only when that left it empty.
fn remove_doomed_dir(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    rel: &Path,
    path: &Path,
    subtree: &mut Vec<DeletedEntry>,
    backup: &VictimBackupPolicy<'_>,
    am_root: bool,
) -> Option<Removal> {
    let holds_mount = || {
        subtree.iter().any(|victim| {
            victim.is_symlink
                && super::is_mounted_folder(&dest_dir.join(&victim.rel)).unwrap_or(true)
        })
    };
    let already_attempted = !backup.enabled && !holds_mount() && {
        // SEC-1.q2 audit row #6
        #[cfg(unix)]
        let wholesale = fast_io::recursive_unlinkat_via_sandbox_or_fallback(
            sandbox, dest_dir, rel, path, am_root,
        );
        #[cfg(not(unix))]
        let _ = am_root;
        #[cfg(not(unix))]
        let wholesale = std::fs::remove_dir_all(path);
        match wholesale {
            Ok(()) => return Some(Removal::Removed),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(_) => true,
        }
    };
    remove_recorded_victims(
        #[cfg(unix)]
        sandbox,
        dest_dir,
        subtree,
        backup,
        already_attempted,
    );
    if subtree.iter().any(|victim| !victim.is_removed()) {
        return Some(Removal::NotEmpty);
    }
    Removal::of(remove_single_dir(
        #[cfg(unix)]
        sandbox,
        dest_dir,
        rel,
        path,
    ))
}

/// [`std::fs::remove_dir_all`], which would also remove a folder where a volume
/// is mounted. A tree that holds one is not empty and stays, and so does a tree
/// with an entry that cannot be looked at. The other entries were deleted
/// before, each by itself, so there is little left to look at.
#[cfg(not(unix))]
fn remove_tree_without_mounts(path: &Path) -> io::Result<()> {
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let listing = match std::fs::read_dir(&directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && directory != path => continue,
            listing => listing?,
        };
        for entry in listing {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_symlink() && super::is_mounted_folder(&entry.path())? {
                return Err(io::Error::from_raw_os_error(
                    super::obstacle::ERROR_DIR_NOT_EMPTY,
                ));
            }
        }
    }
    std::fs::remove_dir_all(path)
}

/// One listed child: its name, whether it is a directory, whether it is a
/// symlink.
type ListedChild = (std::ffi::OsString, bool, bool);

/// Whether the delete pass takes a symlink for the directory it points to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirLinks {
    /// A symlink is not a directory.
    Refuse,
    /// `--keep-dirlinks`: a symlink to a directory is that directory.
    Follow,
}

/// Lists the immediate children of a directory. `rel` is `path` relative to
/// the sandbox base `dest_dir`; `.` is the base itself.
fn read_dir_children(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    rel: &Path,
    path: &Path,
    links: DirLinks,
) -> io::Result<Vec<ListedChild>> {
    let mut out = Vec::new();
    #[cfg(unix)]
    {
        let scan_rel: &Path = if rel.as_os_str() == "." {
            Path::new("")
        } else {
            rel
        };
        let links = match links {
            DirLinks::Refuse => fast_io::SymlinkedDir::Refuse,
            DirLinks::Follow => fast_io::SymlinkedDir::Follow,
        };
        let iter =
            fast_io::read_dir_via_sandbox_or_fallback(sandbox, dest_dir, scan_rel, path, links)?;
        for view in iter.flatten() {
            let kind = view.file_type();
            out.push((
                view.file_name().to_os_string(),
                kind.is_some_and(fast_io::EntryKind::is_dir),
                kind.is_some_and(fast_io::EntryKind::is_symlink),
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dest_dir;
        if links == DirLinks::Refuse
            && rel.as_os_str() != "."
            && !std::fs::symlink_metadata(path)?.is_dir()
        {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        for entry in std::fs::read_dir(path)?.flatten() {
            let ft = entry.file_type().ok();
            out.push((
                entry.file_name(),
                ft.as_ref().is_some_and(std::fs::FileType::is_dir),
                ft.as_ref().is_some_and(std::fs::FileType::is_symlink),
            ));
        }
    }
    Ok(out)
}

/// The listing of a file-list directory the delete pass is to sweep, or `None`
/// when the destination holds no directory of that name: it is passed over
/// without a message. The listing's own open decides, so nothing can take the
/// directory's place in between.
///
/// upstream: generator.c:451-453 `do_delete_pass()` - a name `link_stat()`
/// cannot reach, or that is not a directory, is skipped.
fn unless_no_directory(
    rel: &Path,
    listing: io::Result<Vec<ListedChild>>,
) -> io::Result<Option<Vec<ListedChild>>> {
    match listing {
        Ok(children) => Ok(Some(children)),
        Err(error) if rel.as_os_str() != "." && is_no_directory(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The path of `name` in `dir`, relative to the destination root `.`.
fn child_path(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    if dir.as_os_str() == "." {
        PathBuf::from(name)
    } else {
        dir.join(name)
    }
}

/// Whether a failed listing means that no directory is there: the name is
/// gone, holds something else, or lies behind a symlink that leaves the
/// destination.
fn is_no_directory(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) || fast_io::is_symlink_refusal(error)
}

/// A scanned-directory key ordered by upstream `f_name_cmp` so the parent
/// directories are visited in the same ascending order the generator walks
/// the file list. Directories are always compared as directory entries.
struct DirKey(PathBuf);

impl PartialEq for DirKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for DirKey {}
impl PartialOrd for DirKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for DirKey {
    fn cmp(&self, other: &Self) -> Ordering {
        f_name_cmp_full(&self.0, true, &other.0, true)
    }
}

/// Ascending upstream `f_name_cmp` over two relative paths, treating each
/// as a dir or non-dir entry so the protocol-29 `t_PATH`/`t_ITEM`
/// files-before-dirs ordering upstream's dirlist sort relies on is
/// reproduced. `compare_file_entries` is the full comparator (as opposed to
/// the byte-only `f_name_cmp`), matching `flist.c:f_name_cmp` at
/// protocol >= 29.
fn f_name_cmp_full(a: &Path, a_is_dir: bool, b: &Path, b_is_dir: bool) -> Ordering {
    let ea = make_entry(a, a_is_dir);
    let eb = make_entry(b, b_is_dir);
    compare_file_entries(&ea, &eb)
}

fn make_entry(path: &Path, is_dir: bool) -> FileEntry {
    if is_dir {
        FileEntry::new_directory(path.to_path_buf(), 0o755)
    } else {
        FileEntry::new_file(path.to_path_buf(), 0, 0o644)
    }
}

/// The part of the destination one delete scan covers.
#[derive(Debug, Clone)]
pub(in crate::receiver) enum DeleteScope<'a> {
    /// Every content directory of the whole `file_list`, each checked against
    /// its children anywhere in the list.
    ///
    /// upstream: generator.c:425-458 `do_delete_pass()`.
    WholeList,
    /// One destination directory, checked against the names of
    /// `file_list[range]` - the directory's complete INC_RECURSE sub-list.
    ///
    /// upstream: generator.c:3317-3335 runs `delete_in_dir()` for the sub-list's
    /// parent as the sub-list becomes `cur_flist`, and generator.c:408
    /// `flist_find_ignore_dirness(cur_flist, fp)` scopes the keep-set probe to
    /// that one list.
    Dir {
        /// Destination-relative directory (`.` for the transfer root).
        dir: &'a Path,
        /// Whether `dir` was sent as a top directory.
        top_dir: bool,
        /// Flat `file_list` range of the directory's sub-list.
        range: std::ops::Range<usize>,
    },
}

/// Keep-sets keyed by destination directory, the sorted directories to scan,
/// and which of those are top directories.
type ScanSet = (
    std::collections::HashMap<PathBuf, std::collections::HashSet<std::ffi::OsString>>,
    Vec<PathBuf>,
    std::collections::HashSet<PathBuf>,
);

/// The directory an entry is listed under: its parent, or `.` for a
/// top-level name.
fn parent_dir(relative: &Path) -> PathBuf {
    relative
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

impl ReceiverContext {
    /// Reports a victim that was not removed: a kept directory is named, a
    /// failed removal gets `delete_item()`'s line.
    ///
    /// upstream: delete.c:260-262 and :369-376.
    fn report_removal<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        rel: &Path,
        removal: &Removal,
    ) {
        match removal {
            Removal::Removed => {}
            Removal::NotEmpty => self.report_non_empty_dir(writer, rel),
            Removal::Failed(failure) => {
                self.report_delete_failure(writer, rel, failure);
            }
        }
    }

    /// Deletes extraneous destination entries immediately: scan, unlink, and emit
    /// the `deleting`/`*deleting` lines in one pass. Used by `--delete-before`,
    /// `--delete-during`, and `--delete-after`.
    ///
    /// The sweep's cap continues from the deletions already made to make room,
    /// and the entries it refuses join the run-wide `skipped_deletes`, which the
    /// end of the generator reports through
    /// [`finish_delete_limit`](Self::finish_delete_limit).
    ///
    /// Returns `(stats, io_error_bits)`.
    pub(in crate::receiver) fn delete_extraneous_files<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
    ) -> io::Result<(DeleteStats, i32)> {
        // upstream: delete.c:307 - one global `stats.deleted_files`, so the
        // entries already cleared to make room count against the cap.
        let budget_used = u64::from(self.make_room_delete_stats.get().total());
        let (stats, skipped, io_bits, _) = self.run_delete_scan(
            dest_dir,
            #[cfg(unix)]
            sandbox,
            writer,
            false,
            &DeleteScope::WholeList,
            budget_used,
        )?;
        self.add_skipped_deletes(skipped);
        Ok((stats, io_bits))
    }

    /// Adds deletions the cap refused to the run-wide `skipped_deletes`.
    ///
    /// upstream: delete.c:307-308 - `skipped_deletes++`.
    pub(in crate::receiver) fn add_skipped_deletes(&self, skipped: u64) {
        self.skipped_deletes
            .set(self.skipped_deletes.get() + skipped);
    }

    /// Reports the deletions `--max-delete` refused, once, after the last
    /// deletion of the run, and returns the `io_error` bits that report sets.
    ///
    /// upstream: generator.c:3454-3459 - one `FWARNING` for the run's total
    /// `skipped_deletes`, then `io_error |= IOERR_DEL_LIMIT` so the run exits
    /// `RERR_DEL_LIMIT` (25). `rwrite()` prints it on a client and frames it as
    /// `MSG_WARNING` on a server (log.c:626-635), so a push reports it too.
    pub(in crate::receiver) fn finish_delete_limit<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        skipped: u64,
    ) -> i32 {
        if skipped == 0 {
            return 0;
        }
        // upstream: rwrite() ignores the write result, as the sibling
        // FWARNING sites here do.
        let _ = self.emit_warning_line(
            writer,
            &format!(
                "Deletions stopped due to --max-delete limit ({} skipped)\n",
                logging::comma_num(skipped)
            ),
        );
        crate::generator::io_error_flags::IOERR_DEL_LIMIT
    }

    /// Decides the `--delete-delay` victim set during the transfer walk WITHOUT
    /// unlinking or emitting anything, returning the entries in upstream's
    /// deterministic emission order for a later [`execute_delayed_deletions`].
    ///
    /// upstream: generator.c:221 `remember_delete()` records each doomed entry
    /// into the delete-delay buffer from inside `delete_in_dir()` while the
    /// destination `.rsync-filter` merge files are in their DURING-time state;
    /// only the physical unlink is postponed to `do_delayed_deletions()`
    /// (generator.c:3443). Deciding here - not at flush time - keeps the victim
    /// set identical to `--delete-during` even though the unlink runs late.
    ///
    /// [`execute_delayed_deletions`]: Self::execute_delayed_deletions
    pub(in crate::receiver) fn collect_delayed_deletions<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
    ) -> io::Result<(Vec<DeletedEntry>, i32)> {
        let (_stats, _skipped, io_bits, victims) = self.run_delete_scan(
            dest_dir,
            #[cfg(unix)]
            sandbox,
            writer,
            true,
            &DeleteScope::WholeList,
            0,
        )?;
        Ok((victims, io_bits))
    }

    /// Executes a previously [collected](Self::collect_delayed_deletions)
    /// `--delete-delay` victim set: unlinks each entry and emits its
    /// `deleting`/`*deleting` line, in the order the collector fixed.
    ///
    /// upstream: generator.c:2922 `do_delayed_deletions()` runs after the whole
    /// transfer completes and calls `delete_item()` (which logs and unlinks) for
    /// each remembered victim. Counting happens here, at unlink time, matching
    /// upstream's `stats.deleted_*` increments inside `delete_item`.
    pub(in crate::receiver) fn execute_delayed_deletions<
        'v,
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        victims: &'v [DeletedEntry],
        writer: &mut W,
    ) -> io::Result<(DeleteStats, i32, Vec<&'v DeletedEntry>)> {
        #[cfg(unix)]
        let sandbox_ref = sandbox.map(std::convert::AsRef::as_ref);
        let mut stats = DeleteStats::new();
        let mut io_err_bits = 0;
        let mut removed = Vec::new();
        let emit_itemize = self.should_emit_itemize();
        let server_mode = !self.config.connection.client_mode;
        let protocol = self.protocol.as_u8();
        let suppress_msg_deleted = self.config.deletion.suppress_msg_deleted;
        let mut msg_budget = MsgDeletedBudget::new();
        let recorded = self.delayed_delete_notices.take();
        io_err_bits |= self.report_delete_notices(writer, dest_dir, recorded);
        // upstream: backup.c:copy_valid_path - a --backup-dir victim's parent
        // tree inherits attrs from its source dir; built once for the pass.
        let metadata_opts = self.build_metadata_options();
        for entry in victims {
            let path = dest_dir.join(&entry.rel);
            // upstream: syscall.c:1240-1242 do_unlink() and syscall.c:1951-1953
            // do_rmdir() return 0 under dry_run, so delete_item() logs and
            // counts the victim without removing it.
            let removal = if matches!(entry.removal, Removal::NotEmpty) {
                // Kept when the plan was recorded: named here, in the
                // replay's order, and left in place.
                Some(Removal::NotEmpty)
            } else if self.config.flags.dry_run {
                Some(Removal::Removed)
            } else if entry.is_dir && self.config.flags.backup {
                let mut subtree = Vec::new();
                let mut notices = Vec::new();
                let mut filter = DeletionFilter::Flat(self.delete_pass_chain(dest_dir)?);
                let emptied = record_doomed_dir_descendants(
                    #[cfg(unix)]
                    sandbox_ref,
                    dest_dir,
                    &entry.rel,
                    &path,
                    self.dir_links(),
                    false,
                    &mut filter,
                    &mut notices,
                    &mut subtree,
                )?;
                io_err_bits |= self.report_delete_notices(writer, dest_dir, notices);
                let backup = VictimBackupPolicy {
                    enabled: true,
                    backup_dir: self.config.backup_dir.as_deref(),
                    suffix: self.config.effective_backup_suffix(),
                    metadata_opts: &metadata_opts,
                    backup_dir_cache: &self.backup_dir_cache,
                };
                remove_recorded_victims(
                    #[cfg(unix)]
                    sandbox_ref,
                    dest_dir,
                    &mut subtree,
                    &backup,
                    false,
                );
                let mut child_kept = false;
                for victim in subtree.iter().filter(|victim| !victim.is_removed()) {
                    child_kept = true;
                    self.report_removal(writer, &victim.rel, &victim.removal);
                }
                if child_kept || !emptied {
                    Some(Removal::NotEmpty)
                } else {
                    Removal::of(remove_single_dir(
                        #[cfg(unix)]
                        sandbox_ref,
                        dest_dir,
                        &entry.rel,
                        &path,
                    ))
                }
            } else if entry.is_dir {
                // upstream: delete.c:delete_item() -> delete_dir_contents() for a
                // directory victim; recursive removal mirrors the immediate pass.
                #[cfg(unix)]
                let result = fast_io::recursive_unlinkat_via_sandbox_or_fallback(
                    sandbox_ref,
                    dest_dir,
                    &entry.rel,
                    &path,
                    self.config.am_root().is_set(),
                );
                #[cfg(not(unix))]
                let result = remove_tree_without_mounts(&path);
                Removal::of(result.map_err(|error| DeleteFailure::new(DeleteStep::Rmdir, error)))
            } else {
                // upstream: delete.c:323-346 - back up the victim (when
                // --backup) before unlinking; a preserved victim is already
                // gone, so the direct unlink is skipped.
                #[cfg(unix)]
                let result = super::backup::remove_file_victim(
                    self.config.flags.backup,
                    self.config.backup_dir.as_deref(),
                    self.config.effective_backup_suffix(),
                    &path,
                    &entry.rel,
                    dest_dir,
                    sandbox_ref,
                    &metadata_opts,
                    &self.backup_dir_cache,
                );
                #[cfg(not(unix))]
                let result = super::backup::remove_file_victim(
                    self.config.flags.backup,
                    self.config.backup_dir.as_deref(),
                    self.config.effective_backup_suffix(),
                    &path,
                    dest_dir,
                    &metadata_opts,
                    &self.backup_dir_cache,
                );
                Removal::of(result)
            };
            let Some(removal) = removal else {
                continue;
            };
            if removal.is_removed() {
                count_deletion(&mut stats, entry.is_dir, entry.is_symlink);
                msg_budget.emit(
                    writer,
                    &entry.rel,
                    entry.is_dir,
                    server_mode,
                    protocol,
                    emit_itemize,
                    suppress_msg_deleted,
                )?;
                removed.push(entry);
            } else {
                self.report_removal(writer, &entry.rel, &removal);
            }
        }
        Ok((stats, io_err_bits, removed))
    }

    /// Replays the candidates a `--delete-delay` run remembered through the
    /// serial executor, applying the `--max-delete` cap and the
    /// `--one-file-system` boundary as each one is removed.
    ///
    /// The cap continues from the entries the transfer cleared to make room,
    /// and the candidates it refuses join the run-wide `skipped_deletes`.
    ///
    /// Returns `(stats, io_error_bits)`.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:317-339` - `do_delayed_deletions()` calls
    ///   `delete_item(delbuf, mode, flags | DEL_RECURSE)` per remembered name
    /// - `delete.c:307-311` - the cap is tested as each item is removed, so a
    ///   delayed run spends its budget in replay order
    /// - `flist.c:1778` - the replay lists a doomed directory against
    ///   `filesystem_dev` as the finished walk left it
    pub(in crate::receiver) fn execute_remembered_deletions<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
    ) -> io::Result<(DeleteStats, i32)> {
        let remembered = self.delayed_capped_deletions.take();
        let deletion_chain = self.delete_pass_chain(dest_dir)?;
        #[cfg(unix)]
        let last_listed = self
            .delete_devices
            .borrow()
            .as_ref()
            .map(|devices| engine::delete::MountBoundary::new(devices.current()));
        let mut state = self.capped_delete_state(
            dest_dir,
            #[cfg(unix)]
            sandbox.map(std::sync::Arc::as_ref),
            #[cfg(unix)]
            None,
            self.config.deletion.max_delete.unwrap_or(u64::MAX),
            u64::from(self.effective_del_stats().total()),
            writer,
        );
        for RememberedDir {
            dir,
            mut chain,
            candidates,
        } in remembered
        {
            #[cfg(unix)]
            {
                let follow = self.config.flags.keep_dirlinks || dir == dest_dir;
                state.boundary_dev =
                    last_listed.map(|boundary| boundary.within(self.dest_device(&dir, follow)));
            }
            for candidate in candidates {
                state.delete_item(
                    &candidate.rel,
                    &dir.join(&candidate.name),
                    candidate.is_dir,
                    candidate.is_symlink,
                    true,
                    &mut match chain.as_mut() {
                        Some(chain) => DeletionFilter::PerDir(chain),
                        None => DeletionFilter::Flat(deletion_chain),
                    },
                )?;
            }
        }
        let CappedDeleteState {
            combined,
            skipped,
            io_err_bits,
            ..
        } = state;
        self.add_skipped_deletes(skipped);
        Ok((combined, io_err_bits))
    }

    /// Removes the destination entries named in `names`, each through
    /// upstream's `delete_item()`: itemized, counted, capped by `--max-delete`
    /// and backed up like any other deletion, and only reported under
    /// `--dry-run`. A name with nothing at the destination is passed over.
    ///
    /// `DEL_RECURSE` applies only under `--delete` or `--force`; without it a
    /// directory that lists anything is kept and named.
    ///
    /// The deletions join the run's tally through the cell the make-room sites
    /// use: upstream has one `stats.deleted_*` set for all of them.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2157-2163` - `if (statret == 0) delete_item(fname,
    ///   sx.st.st_mode, del_opts)` for a `--delete-missing-args` entry
    /// - `generator.c:1995` - `del_opts = delete_mode || force_delete ?
    ///   DEL_RECURSE : 0`
    pub(in crate::receiver) fn delete_named_entries<
        'n,
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        names: impl IntoIterator<Item = &'n Path>,
        writer: &mut W,
    ) -> io::Result<()> {
        let deletion_chain = self.delete_pass_chain(dest_dir)?;
        let recurse = self.del_recurse();
        let mut state = self.capped_delete_state(
            dest_dir,
            #[cfg(unix)]
            sandbox,
            #[cfg(unix)]
            None,
            self.config.deletion.max_delete.unwrap_or(u64::MAX),
            u64::from(self.effective_del_stats().total()),
            writer,
        );
        for name in names {
            let target = dest_dir.join(name);
            // upstream: generator.c:2153 gen_entry_stat() is an lstat here, so
            // a symlink is removed rather than followed, and generator.c:2160
            // `statret == 0` leaves a missing destination alone.
            let Ok(kind) = std::fs::symlink_metadata(&target).map(|meta| meta.file_type()) else {
                continue;
            };
            #[cfg(unix)]
            {
                state.boundary_dev = self.make_room_boundary(dest_dir, name, &target);
            }
            state.delete_item(
                name,
                &target,
                kind.is_dir(),
                kind.is_symlink(),
                recurse,
                &mut DeletionFilter::Flat(deletion_chain),
            )?;
        }
        let CappedDeleteState {
            combined, skipped, ..
        } = state;
        self.add_skipped_deletes(skipped);
        let mut total = self.make_room_delete_stats.get();
        total.merge(&combined);
        self.make_room_delete_stats.set(total);
        Ok(())
    }

    /// The filter chain the delete pass consults.
    ///
    /// A server-side receiver reads the client's rules off the wire into
    /// `filter_chain` (setup/context.rs branch A). A client-side pull never
    /// receives the wire filter list, so its rules live in the dedicated
    /// `deletion_filter_chain` built from the local CLI rules (branch B) and
    /// `filter_chain` is empty there. Whichever is populated decides, so a
    /// plain `- name`, a receiver-side `-r name`, or a perishable `-p name`
    /// rule protects a matching destination entry from --delete on both sides,
    /// mirroring upstream generator.c:delete_in_dir() which filters the
    /// get_dirlist() candidates through the same rule list regardless of
    /// transfer role.
    ///
    /// The rules of the merge files above `dest_dir` are part of it, read once
    /// when the first pass asks (exclude.c:904-908): delete_in_dir() and
    /// delete_dir_contents() both go through push_local_filters().
    ///
    /// # Errors
    ///
    /// A merge file above `dest_dir` whose rules cannot be known.
    fn delete_pass_chain(&self, dest_dir: &Path) -> io::Result<&filters::FilterChain> {
        if let Some(chain) = self.delete_chain.get() {
            return Ok(chain);
        }
        let chain = if self.deletion_filter_chain.is_empty() {
            &self.filter_chain
        } else {
            &self.deletion_filter_chain
        };
        if !chain.has_pending_parent_scan() {
            return Ok(chain);
        }
        let mut chain = chain.clone();
        chain.set_transfer_root(dest_dir);
        chain
            .finish_merge_setup(dest_dir)
            .map_err(parent_rules_error)?;
        Ok(self.delete_chain.get_or_init(|| chain))
    }

    /// The boundary for what lies inside `path`, the destination of `name`,
    /// which is removed outside the delete pass. With `-x` no mount inside
    /// `path` is entered; `path` itself is not judged here. `None` without `-x`,
    /// before any lookup.
    #[cfg(unix)]
    fn make_room_boundary(
        &self,
        dest_dir: &Path,
        name: &Path,
        path: &Path,
    ) -> Option<engine::delete::MountBoundary> {
        let pass = self.make_room_device(dest_dir, name)?;
        Some(engine::delete::MountBoundary::new(pass).within(self.dest_device(path, false)))
    }

    /// The device a directory must be on to be removed with `name`, an entry
    /// removed outside the delete pass: a directory in the way of another file
    /// type, or a `--delete-missing-args` name. `None` without `-x`.
    ///
    /// Upstream has the one `filesystem_dev`, so the answer is the directory
    /// the delete pass was in last when the generator reaches `name`: the last
    /// one listed up to it during the walk, the last of the whole list after
    /// `--delete-before`, and the destination root when no pass has run yet
    /// (`--delete-after`, or `--force` alone).
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:169` - `delete_dir_contents()` lists through
    ///   `get_dirlist()`, whose `flist.c:1778` test reads `filesystem_dev`
    /// - `generator.c:2161`, `:2610`, `:2964` - its callers
    /// - `main.c:832` - `filesystem_dev` starts as the root's device
    #[cfg(unix)]
    fn make_room_device(&self, dest_dir: &Path, name: &Path) -> Option<u64> {
        if self.config.flags.one_file_system == 0 {
            return None;
        }
        // Under INC_RECURSE each sub-list is swept just before its entries are
        // generated, so the sweep itself holds the answer.
        let swept = if crate::receiver::ndx_stream::FlistMarkerSink::inc_recurse(self) {
            self.delete_devices
                .borrow()
                .as_ref()
                .map(engine::delete::DeleteDevices::current)
        } else {
            None
        };
        let pass = if !self.delete_pass_is_early() {
            None
        } else if swept.is_some() {
            swept
        } else {
            // The whole-list drivers generate some entries ahead of their one
            // sweep, so the answer comes from the list, not from its progress.
            let changes = self
                .delete_device_changes
                .get_or_init(|| self.whole_list_devices(dest_dir));
            let last = if self.config.deletion.delete_before {
                changes.last()
            } else {
                let order = self.list_order();
                let entry = make_entry(name, false);
                changes
                    .iter()
                    .rev()
                    .find(|(dir, _)| order(&make_entry(dir, true), &entry).is_lt())
            };
            last.map(|(_, device)| *device)
        };
        pass.or_else(|| self.dest_device(dest_dir, true))
    }

    /// Whether the directory at `path`, which stands in the way of another file
    /// type, may be a mount point under `--one-file-system`.
    ///
    /// It is compared with its own parent directory, not with
    /// [`Self::make_room_device`]: that can be the destination root's
    /// filesystem, and an ordinary directory below a mount point differs from
    /// it. A directory that cannot be looked up may be one.
    #[cfg(unix)]
    fn may_be_mount_point(&self, path: &Path) -> bool {
        if self.config.flags.one_file_system == 0 {
            return false;
        }
        let own = self.dest_device(path, false);
        let parent = fast_io::destination_at::directory_of(path)
            .and_then(|parent| self.dest_device(parent, true));
        own.is_none() || own != parent
    }

    /// The content directories of the whole list at which the delete pass
    /// changes device, in list order, each with its new device. Empty when an
    /// earlier I/O error keeps the pass from running.
    ///
    /// upstream: generator.c:377-387 `delete_in_dir()`.
    #[cfg(unix)]
    fn whole_list_devices(&self, dest_dir: &Path) -> Vec<(PathBuf, u64)> {
        let io_error =
            self.flist_reader_io_error() | self.flist_io_error | self.delete_io_error.get();
        if io_error & crate::generator::io_error_flags::IOERR_GENERAL != 0
            && !self.config.deletion.ignore_errors
        {
            return Vec::new();
        }
        let mut dirs: Vec<&FileEntry> = self
            .file_list
            .iter()
            .filter(|entry| entry.is_dir() && entry.content_dir())
            .collect();
        let order = self.list_order();
        dirs.sort_by(|a, b| order(a, b));
        let mut devices = None;
        let mut changes: Vec<(PathBuf, u64)> = Vec::new();
        for entry in dirs {
            let dir = entry.path();
            let dest_path = if dir.as_os_str() == "." {
                dest_dir.to_path_buf()
            } else {
                dest_dir.join(dir)
            };
            let admitted =
                self.admit_delete_dir(&mut devices, dest_dir, dir, &dest_path, entry.top_dir());
            if let Some(device) = admitted
                && changes.last().is_none_or(|(_, last)| *last != device)
            {
                changes.push((dir.clone(), device));
            }
        }
        changes
    }

    /// The comparator the session's protocol sorts the file list with.
    fn list_order(&self) -> fn(&FileEntry, &FileEntry) -> Ordering {
        if self.protocol.as_u8() < 29 {
            protocol::flist::compare_file_entries_pre29
        } else {
            compare_file_entries
        }
    }

    /// Builds the serial executor's bookkeeping for one sweep or replay.
    fn capped_delete_state<'w, W: crate::writer::MsgInfoSender + ?Sized>(
        &'w self,
        dest_dir: &'w Path,
        #[cfg(unix)] sandbox: Option<&'w fast_io::DirSandbox>,
        #[cfg(unix)] boundary_dev: Option<engine::delete::MountBoundary>,
        limit: u64,
        deleted: u64,
        writer: &'w mut W,
    ) -> CappedDeleteState<'w, W> {
        CappedDeleteState {
            dest_dir,
            #[cfg(unix)]
            sandbox,
            #[cfg(unix)]
            boundary_dev,
            links: self.dir_links(),
            limit,
            deleted,
            skipped: 0,
            combined: DeleteStats::new(),
            io_err_bits: 0,
            emit_itemize: self.should_emit_itemize(),
            suppress_msg_deleted: self.config.deletion.suppress_msg_deleted,
            server_mode: !self.config.connection.client_mode,
            protocol: self.protocol.as_u8(),
            backup: self.config.flags.backup,
            backup_dir: self.config.backup_dir.clone(),
            backup_suffix: self.config.effective_backup_suffix().to_owned(),
            metadata_opts: self.build_metadata_options(),
            backup_dir_cache: Arc::clone(&self.backup_dir_cache),
            dry_run: self.config.flags.dry_run,
            receiver: self,
            writer,
        }
    }

    /// Whether this run's delete pass takes a symlink for the directory it
    /// points to.
    ///
    /// upstream: generator.c:451 - `link_stat(fbuf, &st, keep_dirlinks)`.
    const fn dir_links(&self) -> DirLinks {
        if self.config.flags.keep_dirlinks {
            DirLinks::Follow
        } else {
            DirLinks::Refuse
        }
    }

    /// Reports whether the delete pass routes through the serial, leaf-granular
    /// executor (`--max-delete` cap or `--one-file-system` boundary) rather than
    /// the parallel fast path.
    ///
    /// `--delete-delay` defers on either path: the parallel one records its
    /// victims ([`collect_delayed_deletions`](Self::collect_delayed_deletions)),
    /// the serial one its candidates
    /// ([`execute_remembered_deletions`](Self::execute_remembered_deletions)).
    pub(in crate::receiver) fn delete_pass_uses_serial_executor(&self) -> bool {
        #[cfg(unix)]
        {
            self.config.deletion.max_delete.is_some() || self.config.flags.one_file_system >= 1
        }
        #[cfg(not(unix))]
        {
            self.config.deletion.max_delete.is_some()
        }
    }

    /// Scans the destination for extraneous entries and, unless `collect_only`,
    /// unlinks them and emits their `deleting`/`*deleting` lines.
    ///
    /// Groups file list entries by parent directory, then for each destination directory,
    /// scans for entries not present in the source list and removes them. Directories
    /// are removed recursively (depth-first).
    ///
    /// Uses `crate::parallel_io::map_blocking` (rayon's work-stealing pool) for
    /// parallel directory scanning when the directory count exceeds the
    /// `ParallelOp::Deletion` threshold. When `max_delete` is set, an atomic counter
    /// enforces the deletion limit across all parallel workers. Protect/risk filter
    /// rules are evaluated via `FilterChain::allows_deletion()` before each deletion.
    ///
    /// `sandbox` is the SEC-1.e parent-dirfd carrier opened at setup time. When
    /// `Some`, the scan and per-entry deletions route through the sandbox-anchored
    /// `*_via_sandbox_or_fallback` helpers (audit rows #5, #6, #7); when `None`
    /// every site falls back to the path-based `std::fs` syscalls and is
    /// byte-identical to the pre-SEC-1.q2 behaviour.
    ///
    /// When `collect_only` is true the pass records each victim but performs no
    /// unlink and no emission, returning the ordered victim list for a deferred
    /// `--delete-delay` execution (upstream `remember_delete()`).
    ///
    /// `scope` selects the directories scanned and their keep-sets (see
    /// [`DeleteScope`]). `budget_used` is the number of deletions the run has
    /// already made, so a `--max-delete` cap spans every scan of the run the
    /// way upstream's single `stats.deleted_files` counter does
    /// (`delete.c:307`).
    ///
    /// Returns `(stats, skipped, io_error_bits, remembered)`. `remembered` is
    /// empty unless `collect_only` is set: an immediate pass writes its own
    /// daemon-log rows. `skipped` counts the deletions the cap refused
    /// (upstream `skipped_deletes`). Nothing is reported for them here: the
    /// caller settles the run's total once through
    /// [`finish_delete_limit`](Self::finish_delete_limit).
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:delete_in_dir()` - scans one directory, removes unlisted entries
    /// - `generator.c:do_delete_pass()` - full tree walk deletion sweep
    /// - `main.c:1507` - `deletion_count >= max_delete` check
    /// - `exclude.c:check_filter()` - is_excluded() before deletion
    pub(in crate::receiver) fn run_delete_scan<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
        collect_only: bool,
        scope: &DeleteScope<'_>,
        budget_used: u64,
    ) -> io::Result<(DeleteStats, u64, i32, Vec<DeletedEntry>)> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        // upstream: generator.c:356-357 - delete_in_dir() pokes a keepalive
        // (`if (allowed_lull) maybe_send_keepalive(...)`) as it begins scanning a
        // directory, so a remote sender does not time out while the generator is
        // busy sweeping the destination tree without writing to the socket. oc
        // scans directories in parallel workers that cannot reach the writer, so
        // the poke is emitted at the pass boundaries here (entry, and again after
        // the parallel scan) plus per-directory in the serial capped executor.
        // A strict no-op unless --timeout is set (allowed_lull None).
        writer.maybe_send_keepalive_once_written()?;

        let max_delete = self.config.deletion.max_delete;

        let deletion_chain = self.delete_pass_chain(dest_dir)?;

        // Whether the deletion chain carries per-directory merge configs
        // (`.rsync-filter`, dir-merge `.filt`/`.filt2`). Computed up front so it
        // can gate both the scan-target expansion below and the per-worker
        // reload further down. When there are no per-dir merge configs the
        // deletion pass behaves exactly as before: dirs_to_scan is keyed off
        // parents-with-a-visible-child and the flat global chain decides.
        let needs_perdir_merge = deletion_chain.has_per_dir_merge();

        #[cfg_attr(not(unix), allow(unused_variables))]
        let (dir_children, dirs_to_scan, top_dirs) = match scope {
            DeleteScope::WholeList => self.whole_list_scan_set(),
            DeleteScope::Dir {
                dir,
                top_dir,
                range,
            } => self.segment_scan_set(dir, *top_dir, range.clone()),
        };
        logging::debug_log!(
            Del,
            2,
            "delete pass scanning {} directories (needs_perdir_merge={needs_perdir_merge})",
            dirs_to_scan.len()
        );

        // --max-delete must count every filesystem entry actually removed,
        // including the leaves inside an extraneous directory, and stop
        // mid-traversal once the limit is reached. The parallel path below
        // removes a doomed subdirectory wholesale (`recursive_unlinkat`) and
        // counts it as a single deletion, silently exceeding the cap for
        // directory subtrees. Route capped runs through a serial,
        // leaf-granular executor that mirrors upstream delete.c:307/353
        // (guard-before-delete, increment-on-success).
        // Route to the serial, leaf-granular executor when either `--max-delete`
        // is set (cap enforcement) or `--one-file-system` is active (mount-point
        // boundary enforcement). Both need the depth-first, per-entry decision
        // the parallel wholesale-remove fast path cannot express: the cap must
        // count individual leaves, and the mount check must preserve a foreign
        // filesystem nested anywhere inside a doomed subtree while pinning its
        // parent. When neither is set the parallel fast path runs unchanged, so
        // the common (no `-x`, no cap) delete pass pays zero extra cost.
        if self.delete_pass_uses_serial_executor() {
            // A one-file-system run without `--max-delete` has no cap, so an
            // unreachable u64::MAX sentinel keeps the executor's guard-before-
            // delete logic intact without ever tripping the limit warning.
            let limit = max_delete.unwrap_or(u64::MAX);
            let (stats, skipped, io_err_bits) = self.delete_extraneous_files_capped(
                dest_dir,
                &dir_children,
                dirs_to_scan,
                #[cfg(unix)]
                &top_dirs,
                deletion_chain,
                needs_perdir_merge,
                #[cfg(unix)]
                sandbox,
                writer,
                limit,
                budget_used,
                collect_only,
            )?;
            return Ok((stats, skipped, io_err_bits, Vec::new()));
        }

        // Atomic counter for max_delete enforcement across parallel workers.
        // upstream: main.c:1507 - deletion_count >= max_delete
        let deletions_performed = Arc::new(AtomicU64::new(0));

        // Share directory children map and filter chains across workers.
        //
        // Two chains are carried: `flat_chain` is the global rules snapshot
        // used when no per-directory merge files are in play, and `merge_chain`
        // is the deletion-pass chain that knows about per-directory merge
        // configs (`.rsync-filter`, dir-merge `.filt`/`.filt2`).
        //
        // upstream: generator.c:369 delete_in_dir() ->
        // change_local_filter_dir() -> exclude.c:push_local_filters() reloads
        // each destination directory's per-directory merge file(s) (including
        // nested merges) before is_excluded() tests a deletion candidate, so a
        // merge file's own protect rule (and any merge-driven excludes) take
        // effect during deletion. Carry the transfer root so leading-`/` rules
        // in those merge files re-anchor correctly, and remember whether any
        // per-directory merge configs exist so workers only pay the reload cost
        // when the chain actually has per-dir merges.
        let dir_children = Arc::new(dir_children);
        let flat_chain = Arc::new({
            let mut chain = deletion_chain.clone();
            chain.set_transfer_root(dest_dir.to_path_buf());
            chain
        });
        let merge_chain = Arc::new({
            let mut chain = deletion_chain.clone();
            chain.set_transfer_root(dest_dir.to_path_buf());
            chain
        });
        let dest_dir_owned = dest_dir.to_path_buf();
        // SEC-1.q2: clone the sandbox `Arc` into the worker closure so
        // every per-directory job can route its scan and per-entry
        // deletions through the sandbox-anchored `*at` helpers without
        // contending on a mutex. The carrier is `None` when the
        // destination dir could not be opened at setup time, and on
        // Windows where the carrier is not used (NTFS handle semantics
        // already close the symlink-swap window, per the SEC-1.l audit).
        #[cfg(unix)]
        let sandbox_for_workers = sandbox.cloned();

        // upstream: delete.c:323-346 - each file victim is backed up (when
        // --backup) before it is unlinked. The workers hold no `self`, so carry
        // the backup settings as owned values the `move` closure can consult.
        let backup_enabled = self.config.flags.backup;
        // upstream: syscall.c:1240-1242 / :1951-1953 - under dry_run the unlink
        // and rmdir are no-ops, but the victim is still logged and counted.
        let dry_run = self.config.flags.dry_run;
        let backup_dir_owned: Option<PathBuf> = self.config.backup_dir.clone();
        let backup_suffix: String = self.config.effective_backup_suffix().to_owned();
        // upstream: backup.c:copy_valid_path - the --backup-dir parent tree
        // inherits attrs from the source dir. Workers hold no `self`, so carry
        // the metadata policy as an owned, shareable value.
        let metadata_opts_owned = self.build_metadata_options();
        let backup_dir_cache = Arc::clone(&self.backup_dir_cache);
        // Only a daemon log renders a victim's full mode (`%B`).
        let capture_mode = self.captures_victim_modes();

        // The pass runs in two parallel phases. The first lists every
        // directory and decides its victims without touching the tree; the
        // second removes them. Between the two, the first directory (in walk
        // order) that could not be listed ends the pass: upstream raises
        // IOERR_GENERAL there, and every later delete_in_dir() then refuses
        // to delete (generator.c:365-372), so no later directory may lose an
        // entry. The writer is not Send, so every notice and row is emitted
        // from here, after the phase that produced it.
        let threshold = self
            .parallel_thresholds
            .for_op(crate::parallel_io::ParallelOp::Deletion);
        let links = self.dir_links();
        let plan_dest_dir = dest_dir_owned.clone();
        #[cfg(unix)]
        let plan_sandbox = sandbox_for_workers.clone();
        // upstream: delete.c:delete_dir_contents() lists a doomed directory
        // when delete_item() reaches it. A --backup-dir inside the
        // destination gains entries from earlier victims' backups, so a
        // doomed directory's planned listing is taken again just before it
        // is removed. Whether an absolute one lies inside cannot be told from
        // its spelling: either path may lead through a symlink.
        let relist_doomed = backup_enabled && backup_dir_owned.is_some();
        let apply_flat_chain = Arc::clone(&flat_chain);
        let apply_merge_chain = Arc::clone(&merge_chain);
        let plan_dir = move |dir_relative: &Path| -> io::Result<Option<DirPlan>> {
            let dest_dir_owned = &plan_dest_dir;
            let dest_path = if dir_relative.as_os_str() == "." {
                dest_dir_owned.clone()
            } else {
                dest_dir_owned.join(dir_relative)
            };
            let mut plan = DirPlan::default();

            let Some(keep) = dir_children.get(dir_relative) else {
                return Ok(Some(plan));
            };

            #[cfg(unix)]
            let sandbox_ref = plan_sandbox.as_deref();
            let listing = read_dir_children(
                #[cfg(unix)]
                sandbox_ref,
                dest_dir_owned,
                dir_relative,
                &dest_path,
                links,
            );
            let mut listed = match unless_no_directory(dir_relative, listing) {
                Ok(Some(listed)) => listed,
                Ok(None) => return Ok(None),
                Err(error) => {
                    plan.unlisted = DeleteNotice::list_failed(&dest_path, error);
                    return Ok(Some(plan));
                }
            };

            // upstream parity: reload this destination directory's
            // per-directory merge rules (and its inheriting ancestors')
            // so dir-merge self-exclusion and merge-driven excludes are
            // active while deciding deletions. Only entered when the
            // deletion chain has per-dir merge configs; otherwise the
            // flat global chain is consulted directly.
            // `reload_for_directory` takes `&mut self`, so each worker
            // reloads onto its own clone of the merge chain.
            let mut local_chain = if needs_perdir_merge {
                let mut chain = (*merge_chain).clone();
                chain.reload_for_directory(dest_dir_owned, dir_relative)?;
                Some(chain)
            } else {
                None
            };

            // upstream: generator.c:delete_in_dir() emits this at
            // `DEBUG_GTE(DEL, 2)` for every destination directory whose
            // contents are scanned for deletion.
            debug_log!(
                Del,
                2,
                "delete_in_dir({})",
                fast_io::plain_path(&dest_path).display()
            );

            // upstream: generator.c:390-394 - the dirlist is sorted and
            // walked from the end. The visit order is observable: a
            // removal can change what a later one finds, as when a
            // victim is backed up into a --backup-dir that is itself
            // further down the list.
            sort_reverse_dirlist_by(&mut listed, |entry| (Path::new(&entry.0), entry.1));

            for (name, is_dir, is_symlink) in listed {
                let normalized = normalize_filename_for_compare(&name);
                if keep.contains(&normalized) {
                    continue;
                }

                // upstream: generator.c:delete_in_dir() - is_excluded()
                // check before deletion. allows_deletion() evaluates
                // protect/risk rules from the global filter chain.
                //
                // Strip the implicit "." directory prefix when scanning
                // the deletion root so a glob like `?` does not see the
                // dot as a single-character directory component. Without
                // this, descendant matchers (e.g. `?/**`) would match
                // top-level deletion candidates as if they sat under a
                // single-char parent, suppressing legitimate deletes.
                let rel_for_filter = child_path(dir_relative, &name);
                let allows = match &local_chain {
                    Some(chain) => chain.allows_deletion(&rel_for_filter, is_dir),
                    None => flat_chain.allows_deletion(&rel_for_filter, is_dir),
                };
                if !allows {
                    // upstream: generator.c:delete_in_dir() - an excluded
                    // entry never enters get_dirlist()'s candidate set, so
                    // it is silently protected from deletion. We surface
                    // that protection at `DEBUG_GTE(DEL, 3)` so the
                    // per-candidate decision is observable, mirroring the
                    // `--debug=DEL` diagnostic granularity of upstream.
                    debug_log!(
                        Del,
                        3,
                        "not deleting {} (protected by filter rule)",
                        rel_for_filter.display()
                    );
                    continue;
                }

                // Check max_delete limit before each deletion.
                if let Some(limit) = max_delete {
                    let current = deletions_performed.load(Ordering::Relaxed);
                    if current >= limit {
                        break;
                    }
                    deletions_performed.fetch_add(1, Ordering::Relaxed);
                }

                let path = dest_path.join(&name);
                // Deletion-root-relative path of this entry, rooted at
                // the receiver's sandbox base (`dest_dir_owned`). Top-
                // level entries are bare names ("delete.txt"), not
                // "./delete.txt" (upstream log_delete, delete.c:352).
                let entry_rel: PathBuf = child_path(dir_relative, &name);

                // upstream: delete.c:183-246 delete_dir_contents() logs
                // (via delete_item()->log_delete()) every descendant of
                // a doomed directory, children first, before the
                // directory's own line. The parallel fast path removes
                // the subtree wholesale below, so enumerate the
                // descendants here (read-only) and record each as its
                // own deletion; order_deletions_upstream re-derives the
                // children-before-directory emission order. Only a real
                // directory is walked - a symlink (even to a directory)
                // is a leaf. Empty for files, so the common path is
                // unchanged.
                let mut subtree: Vec<DeletedEntry> = Vec::new();
                let mut filter = match local_chain.as_mut() {
                    Some(chain) => DeletionFilter::PerDir(chain),
                    None => DeletionFilter::Flat(&flat_chain),
                };
                let emptied = !is_dir
                    || is_symlink
                    || record_doomed_dir_descendants(
                        #[cfg(unix)]
                        sandbox_ref,
                        dest_dir_owned,
                        &entry_rel,
                        &path,
                        links,
                        capture_mode,
                        &mut filter,
                        &mut plan.notices,
                        &mut subtree,
                    )?;
                let mode = victim_mode(
                    capture_mode,
                    #[cfg(unix)]
                    sandbox_ref,
                    dest_dir_owned,
                    &entry_rel,
                    &path,
                    is_dir,
                    is_symlink,
                );
                // upstream: delete.c:delete_item() emits this at
                // `DEBUG_GTE(DEL, 2)` just before removing the entry.
                debug_log!(
                    Del,
                    2,
                    "delete_item({}) mode={:o}",
                    fast_io::plain_path(&path).display(),
                    mode
                );

                plan.victims.push(PlannedVictim {
                    rel: entry_rel,
                    path,
                    is_dir,
                    is_symlink,
                    mode,
                    emptied,
                    subtree,
                });
            }
            Ok(Some(plan))
        };
        let planned = crate::parallel_io::map_blocking(dirs_to_scan, threshold, move |dir| {
            let plan = plan_dir(&dir);
            (dir, plan)
        });

        let mut plans = plans_beside_passed_over(planned);

        // upstream: generator.c:365-372 - the directory whose listing failed
        // still loses its other victims; only the directories after it are
        // spared, and only without --ignore-errors. A --delete-delay pass
        // lists the directory here too, but only remembers its victims
        // (generator.c:413-414); their contents are listed when
        // do_delayed_deletions() replays them, ungated (generator.c:317-339),
        // so a listing failure below a victim stops nothing.
        let mut io_err_bits: i32 = 0;
        let blocked_from = if self.config.deletion.ignore_errors {
            None
        } else {
            plans
                .iter()
                .position(|plan| {
                    plan.as_ref().is_ok_and(|plan| {
                        if collect_only {
                            plan.unlisted.is_some()
                        } else {
                            plan.list_failed()
                        }
                    })
                })
                .map(|failed| failed + 1)
        };
        let blocked = blocked_from.is_some_and(|end| end < plans.len());
        if let Some(end) = blocked_from {
            plans.truncate(end);
        }
        let mut ready = Vec::with_capacity(plans.len());
        for plan in plans {
            // A directory whose rules cannot be known ends the run here: the
            // directories before it are reported, and none has lost an entry.
            let mut plan = plan?;
            let unlisted = plan.unlisted.take().into_iter().collect();
            io_err_bits |= self.report_delete_notices(writer, dest_dir, unlisted);
            let notices = std::mem::take(&mut plan.notices);
            if collect_only {
                self.delayed_delete_notices.borrow_mut().extend(notices);
            } else {
                io_err_bits |= self.report_delete_notices(writer, dest_dir, notices);
            }
            ready.push(plan);
        }

        #[cfg(unix)]
        let exec_sandbox = sandbox_for_workers;
        let am_root = self.config.am_root().is_set();
        let per_dir_results: Vec<SweptDir> =
            crate::parallel_io::map_blocking(ready, threshold, move |plan| {
                #[cfg(unix)]
                let sandbox_ref = exec_sandbox.as_deref();
                let mut stats = DeleteStats::new();
                let mut deleted_paths = Vec::new();
                let mut notices = Vec::new();
                let mut stop = None;
                for victim in plan.victims {
                    let PlannedVictim {
                        rel: entry_rel,
                        path,
                        is_dir,
                        is_symlink,
                        mode,
                        emptied,
                        mut subtree,
                    } = victim;
                    let backup_policy = VictimBackupPolicy {
                        enabled: backup_enabled,
                        backup_dir: backup_dir_owned.as_deref(),
                        suffix: &backup_suffix,
                        metadata_opts: &metadata_opts_owned,
                        backup_dir_cache: &backup_dir_cache,
                    };
                    if collect_only || dry_run {
                        for recorded in subtree.iter().filter(|v| v.is_removed()) {
                            count_deletion(&mut stats, recorded.is_dir, recorded.is_symlink);
                        }
                        deleted_paths.extend(subtree);
                        if emptied {
                            count_deletion(&mut stats, is_dir, is_symlink);
                        }
                        // upstream: delete.c:260-262 - the directory a kept
                        // child pins is named after its victims, not removed.
                        deleted_paths.push(DeletedEntry {
                            rel: entry_rel,
                            is_dir,
                            is_symlink,
                            mode,
                            removal: if emptied {
                                Removal::Removed
                            } else {
                                Removal::NotEmpty
                            },
                        });
                    } else {
                        let emptied = if relist_doomed && is_dir && !is_symlink {
                            subtree.clear();
                            let parent = entry_rel
                                .parent()
                                .filter(|parent| !parent.as_os_str().is_empty())
                                .unwrap_or(Path::new("."));
                            let mut relist = || {
                                let mut chain = if needs_perdir_merge {
                                    let mut chain = (*apply_merge_chain).clone();
                                    chain.reload_for_directory(&dest_dir_owned, parent)?;
                                    Some(chain)
                                } else {
                                    None
                                };
                                let mut filter = match chain.as_mut() {
                                    Some(chain) => DeletionFilter::PerDir(chain),
                                    None => DeletionFilter::Flat(&apply_flat_chain),
                                };
                                record_doomed_dir_descendants(
                                    #[cfg(unix)]
                                    sandbox_ref,
                                    &dest_dir_owned,
                                    &entry_rel,
                                    &path,
                                    links,
                                    capture_mode,
                                    &mut filter,
                                    &mut notices,
                                    &mut subtree,
                                )
                            };
                            match relist() {
                                Ok(emptied) => emptied,
                                // This victim and the ones after it stay.
                                Err(error) => {
                                    stop = Some(error);
                                    break;
                                }
                            }
                        } else {
                            emptied
                        };
                        let removal = if !emptied {
                            // The directory a protected descendant keeps
                            // stays; only its recorded victims go.
                            remove_recorded_victims(
                                #[cfg(unix)]
                                sandbox_ref,
                                &dest_dir_owned,
                                &mut subtree,
                                &backup_policy,
                                false,
                            );
                            Some(Removal::NotEmpty)
                        } else if is_dir && !is_symlink {
                            remove_doomed_dir(
                                #[cfg(unix)]
                                sandbox_ref,
                                &dest_dir_owned,
                                &entry_rel,
                                &path,
                                &mut subtree,
                                &backup_policy,
                                am_root,
                            )
                        } else {
                            // upstream: delete.c:323-346 - back up the
                            // file victim (when --backup) before unlinking
                            // it. SEC-1.q2 audit row #7: the fallback
                            // unlink still routes through the sandbox dirfd.
                            #[cfg(unix)]
                            let result = super::backup::remove_file_victim(
                                backup_enabled,
                                backup_dir_owned.as_deref(),
                                &backup_suffix,
                                &path,
                                &entry_rel,
                                &dest_dir_owned,
                                sandbox_ref,
                                &metadata_opts_owned,
                                &backup_dir_cache,
                            );
                            #[cfg(not(unix))]
                            let result = super::backup::remove_file_victim(
                                backup_enabled,
                                backup_dir_owned.as_deref(),
                                &backup_suffix,
                                &path,
                                &dest_dir_owned,
                                &metadata_opts_owned,
                                &backup_dir_cache,
                            );
                            Removal::of(result)
                        };
                        // upstream: delete_item() bumps stats.deleted_*
                        // once per removed entry.
                        for removed in subtree.iter().filter(|v| v.is_removed()) {
                            count_deletion(&mut stats, removed.is_dir, removed.is_symlink);
                        }
                        deleted_paths.extend(subtree);
                        if let Some(removal) = removal {
                            if removal.is_removed() {
                                count_deletion(&mut stats, is_dir, is_symlink);
                            }
                            // Lines are emitted after the parallel pass,
                            // in upstream's order (see
                            // `order_deletions_upstream`), so the unlinks
                            // stay parallel.
                            deleted_paths.push(DeletedEntry {
                                rel: entry_rel,
                                is_dir,
                                is_symlink,
                                mode,
                                removal,
                            });
                        }
                    }
                }
                SweptDir {
                    stats,
                    entries: deleted_paths,
                    notices,
                    stop,
                }
            });

        // upstream: generator.c:356-357 - the parallel scan above ran the
        // per-directory delete_in_dir work with no writer access, so poke the
        // keepalive here at the far edge of that silent window before the serial
        // emission loop. A strict no-op unless --timeout is set.
        writer.maybe_send_keepalive_once_written()?;

        let mut combined = DeleteStats::new();
        let mut all_deleted: Vec<DeletedEntry> = Vec::new();
        // (populated below; reordered post-loop by order_deletions_upstream)
        let mut stop = None;
        for swept in per_dir_results {
            let s = swept.stats;
            io_err_bits |= self.report_delete_notices(writer, dest_dir, swept.notices);
            combined.files = combined.files.saturating_add(s.files);
            combined.dirs = combined.dirs.saturating_add(s.dirs);
            combined.symlinks = combined.symlinks.saturating_add(s.symlinks);
            combined.devices = combined.devices.saturating_add(s.devices);
            combined.specials = combined.specials.saturating_add(s.specials);

            all_deleted.extend(swept.entries);
            stop = stop.or(swept.stop);
        }

        // Emit the `deleting`/`*deleting` lines in upstream's deterministic
        // per-directory sorted order. The parallel workers unlinked (and
        // recorded) entries in hash-random / read_dir order; re-deriving the
        // emission order here keeps the observable output byte-for-byte
        // identical to upstream without serializing the unlinks.
        // upstream: log.c:log_delete() emits one line per deleted item.
        let all_deleted = order_deletions_upstream(all_deleted);
        // In collect_only mode nothing has been unlinked yet: skip emission so
        // the `deleting`/`*deleting` lines appear only when the deferred
        // `--delete-delay` executor actually removes each victim, matching
        // upstream where log_delete() fires from delete_item() inside
        // do_delayed_deletions() (generator.c:3443), not at remember_delete()
        // time. The ordered victim list is returned for that later execution.
        if !collect_only {
            let emit_itemize = self.should_emit_itemize();
            let server_mode = !self.config.connection.client_mode;
            let protocol = self.protocol.as_u8();
            let suppress_msg_deleted = self.config.deletion.suppress_msg_deleted;
            let mut msg_budget = MsgDeletedBudget::new();
            for entry in &all_deleted {
                match &entry.removal {
                    // upstream: log.c:1125 log_delete() - a server generator
                    // forwards the raw name as MSG_DELETED; a local/client
                    // receiver renders "deleting %n" directly (%n appends a
                    // trailing slash for dirs).
                    Removal::Removed => msg_budget.emit(
                        writer,
                        &entry.rel,
                        entry.is_dir,
                        server_mode,
                        protocol,
                        emit_itemize,
                        suppress_msg_deleted,
                    )?,
                    Removal::NotEmpty | Removal::Failed(_) => {
                        self.report_removal(writer, &entry.rel, &entry.removal);
                    }
                }
            }
        }
        // A remembered plan keeps its kept directories so the replay names
        // them in order; nothing was removed or failed yet.
        let remembered = if collect_only {
            all_deleted
        } else {
            self.record_daemon_log_deletions(all_deleted.iter().filter(|entry| entry.is_removed()));
            Vec::new()
        };

        // The stop ends the run only now: the workers had already deleted
        // entries, and each of them has been reported.
        if let Some(stop) = stop {
            return Err(stop);
        }

        if blocked {
            self.io_error_blocks_deletion(io_err_bits, writer);
        }

        // Only the serial executor above enforces a cap, so nothing is skipped
        // on this path.
        Ok((combined, 0, io_err_bits, remembered))
    }

    /// Records a directory this run just created, for a delete pass that runs
    /// after the directories exist.
    ///
    /// Upstream creates a directory and sweeps it in one step, and gives one it
    /// had to create the current device rather than the new directory's own, so
    /// a new top directory opens no filesystem.
    /// `--delete-before` sweeps before anything is created and skips it.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2353-2354` - `if (real_ret != 0 && one_file_system)
    ///   real_sx.st.st_dev = filesystem_dev`
    /// - `generator.c:451-453` - `do_delete_pass()` passes a missing one over
    #[cfg(unix)]
    pub(in crate::receiver) fn note_created_dir(&self, entry: &FileEntry) {
        if self.config.flags.one_file_system >= 1
            && self.config.flags.delete
            && !self.config.flags.dry_run
            && entry.path().as_os_str() != "."
        {
            self.created_dirs.borrow_mut().insert(entry.path().clone());
        }
    }

    /// The device of the destination directory at `path`, or `None` when it is
    /// not one or cannot be stat'd. `follow` resolves a symlink at `path` itself.
    #[cfg(unix)]
    fn dest_device(&self, path: &Path, follow: bool) -> Option<u64> {
        self.stat_dest_device(path, follow).ok().flatten()
    }

    /// The device of the destination directory at `path`, or `None` when it is
    /// not a directory.
    ///
    /// The lookup starts from the directory the run entered, as the removals
    /// do, so a destination symlink that is swapped during the run cannot give
    /// the device of another tree. `--insecure-links` holds no directory; there
    /// the lookup goes by path.
    ///
    /// upstream: generator.c:451 `link_stat()` takes a name relative to the
    /// directory main.c:809 entered.
    #[cfg(unix)]
    fn stat_dest_device(&self, path: &Path, follow: bool) -> io::Result<Option<u64>> {
        let meta = if follow {
            fast_io::destination_at::metadata(path)
        } else {
            fast_io::destination_at::symlink_metadata(path)
        }?;
        #[cfg(test)]
        if let Some((inode, device)) = self.mounted_inode
            && inode == meta.ino()
        {
            return Ok(Some(device));
        }
        #[cfg(test)]
        if let Some(device) = path
            .ancestors()
            .find_map(|mount| self.mounted_devices.get(mount))
        {
            return Ok(Some(*device));
        }
        Ok(meta.is_dir().then(|| meta.dev()))
    }

    /// Applies the `--one-file-system` rule to the next directory of the delete
    /// pass. Returns the device its entries are measured against, or `None`
    /// when the directory must not be listed.
    ///
    /// Must be called once per content directory, in file-list order.
    ///
    /// upstream: generator.c:377-387 `delete_in_dir()`.
    #[cfg(unix)]
    fn enter_delete_dir(
        &self,
        dest_dir: &Path,
        dir_relative: &Path,
        dest_path: &Path,
        top_dir: bool,
    ) -> Option<u64> {
        self.admit_delete_dir(
            &mut self.delete_devices.borrow_mut(),
            dest_dir,
            dir_relative,
            dest_path,
            top_dir,
        )
    }

    /// Moves `devices` to the next directory of a delete pass and returns its
    /// device, or `None` when the rule keeps the pass out of the directory.
    #[cfg(unix)]
    fn admit_delete_dir(
        &self,
        devices: &mut Option<engine::delete::DeleteDevices>,
        dest_dir: &Path,
        dir_relative: &Path,
        dest_path: &Path,
        top_dir: bool,
    ) -> Option<u64> {
        let devices = devices.get_or_insert_with(|| {
            engine::delete::DeleteDevices::new(self.dest_device(dest_dir, true).unwrap_or(0))
        });
        // upstream: generator.c:2253-2271 - incremental recursion with directory
        // times to keep makes a directory on an earlier visit, so the visit
        // that deletes in it finds it on its own filesystem.
        let made_on_earlier_visit = crate::receiver::ndx_stream::FlistMarkerSink::inc_recurse(self)
            && self.config.flags.times
            && !self.config.effective_omit_dir_times();
        let just_created = !self.config.deletion.delete_after
            && !made_on_earlier_visit
            && self.created_dirs.borrow().contains(dir_relative);
        let device = if just_created {
            if self.config.deletion.delete_before {
                return None;
            }
            devices.current()
        } else {
            // upstream: generator.c:451, :2153 - both stats follow only under
            // keep_dirlinks; the root was entered with chdir().
            let follow = self.config.flags.keep_dirlinks || dir_relative.as_os_str() == ".";
            self.dest_device(dest_path, follow)?
        };
        devices.admits(top_dir, device).then(|| devices.current())
    }

    /// Scan set of a whole-list sweep: every content directory in `file_list`,
    /// each keyed to the names listed under it anywhere in the list.
    fn whole_list_scan_set(&self) -> ScanSet {
        use std::collections::{HashMap, HashSet};
        use std::ffi::OsString;

        // Build directory -> children map from the file list.
        // Use owned OsString keys so the map can be shared across threads.
        // On macOS, normalize filenames to NFC so that NFD names from read_dir
        // match NFC names from the sender's file list.
        let mut dir_children: HashMap<PathBuf, HashSet<OsString>> = HashMap::new();

        // upstream: generator.c:do_delete_pass() (376), recv_generator (1534),
        // and the inc-recurse delete-during loop (2317) all call delete_in_dir()
        // for a flist directory ONLY when it carries FLAG_CONTENT_DIR - a
        // directory the sender actually recursed into. A non-content dir gets
        // change_local_filter_dir() instead and is never scanned for deletion.
        // The transfer root "." is a content dir for a recursive transfer but
        // not for --files-from, where the root is sent as an implied dir
        // (flist.c:2747 send_file_name(".", ... & ~FLAG_CONTENT_DIR), decoded as
        // content_dir() == false). Likewise every implied parent dir created
        // under --files-from / --relative clears FLAG_CONTENT_DIR
        // (flist.c:2251). Only content dirs are scan targets; scanning an
        // implied dir would delete a stale destination file inside it that
        // upstream preserves (DATA-LOSS).
        //
        // `content_dirs` records exactly which file-list directories carry the
        // flag, so `dirs_to_scan` can be filtered to them below. The keep-set
        // map (`dir_children`) is still built for every parent - it only decides
        // which children survive a scan, not whether the parent is scanned.
        let mut root_is_content_dir = false;
        let mut content_dirs: HashSet<PathBuf> = HashSet::new();
        let mut top_dirs: HashSet<PathBuf> = HashSet::new();

        for entry in &self.file_list {
            let relative = entry.path();
            // upstream: flist.c:1499-1504 - only a content directory gets
            // FLAG_TOP_DIR; a parent implied by --relative carries the same
            // wire bit but becomes FLAG_IMPLIED_DIR.
            if entry.is_dir() && entry.content_dir() && entry.top_dir() {
                top_dirs.insert(relative.clone());
            }
            if relative.as_os_str() == "." {
                if entry.is_dir() && entry.content_dir() {
                    root_is_content_dir = true;
                }
                continue;
            }
            let parent = parent_dir(relative);
            if let Some(name) = relative.file_name() {
                dir_children
                    .entry(parent)
                    .or_default()
                    .insert(normalize_filename_for_compare(name));
            }

            // upstream: generator.c:delete_in_dir() runs for EVERY content
            // directory in the file list, regardless of whether any of that
            // directory's source children are visible in the flist. A content
            // directory whose source children are all filter-hidden (e.g.
            // `--filter='hide,! */'`) must still be scanned so its extraneous
            // destination entries are removed; keying the scan set solely off
            // parents-with-a-visible-child leaves those entries undeleted.
            // Register every content directory as its own scan target with a
            // (possibly empty) keep-set. An implied (non-content) directory is
            // NOT a scan target - upstream skips its delete_in_dir() entirely -
            // so it is deliberately excluded here and filtered out of
            // `dirs_to_scan` below. Protection of entries that must survive a
            // scanned dir is the responsibility of the per-candidate
            // `allows_deletion` check below - which consults the per-directory
            // merge chain when one is reloaded for the directory, and otherwise
            // the flat global chain (complete when no per-dir merges exist) -
            // not of pruning the scan set.
            if entry.is_dir() && entry.content_dir() {
                dir_children.entry(relative.clone()).or_default();
                content_dirs.insert(relative.clone());
            }
        }

        // upstream: generator.c:do_delete_pass() runs delete_in_dir(".") only
        // when the received root carries FLAG_CONTENT_DIR. For a recursive
        // transfer the root is a content dir even when every source entry is
        // filter-excluded (e.g. `--exclude='*' --delete-excluded`, whose file
        // list contains only "."), so top-level extraneous entries are still
        // removed. For --files-from the root is an implied (non-content) dir, so
        // its stale top-level destination entries are preserved. Register "."
        // with a (possibly empty) keep-set only in the content-dir case.
        if root_is_content_dir {
            dir_children.entry(PathBuf::from(".")).or_default();
            content_dirs.insert(PathBuf::from("."));
        }

        // Sort the scan set so directory processing is deterministic across
        // process runs. `HashMap::keys()` yields hash-randomized order, which
        // would make the emitted `deleting`/`*deleting` stream vary run to run.
        // The final emission order is re-derived from the deleted set in
        // `order_deletions_upstream`; sorting here keeps the scan/unlink work
        // itself reproducible without serializing it.
        // Restrict the scan set to content directories. The keep-set map keys
        // also include implied parent directories inferred from a visible
        // child (e.g. `subdir` for a `--files-from` entry `subdir/file`), which
        // upstream never scans for deletion (FLAG_CONTENT_DIR is clear). Scanning
        // one would delete a stale destination file inside the implied dir that
        // upstream preserves (DATA-LOSS). Filtering by `content_dirs` keeps the
        // scan targets exactly the directories whose received entry carries
        // FLAG_CONTENT_DIR, matching the generator.c:443/2364/2317 gate.
        let mut dirs_to_scan: Vec<PathBuf> = dir_children
            .keys()
            .filter(|dir| content_dirs.contains(*dir))
            .cloned()
            .collect();
        dirs_to_scan.sort_unstable();
        (dir_children, dirs_to_scan, top_dirs)
    }

    /// Scan set of one INC_RECURSE sub-list: the single directory `dir`, keyed
    /// to the names `file_list[range]` lists under it.
    ///
    /// The caller has already applied upstream's `FLAG_CONTENT_DIR` gate to
    /// `dir` (generator.c:3329), so it is scanned unconditionally. Only
    /// entries whose parent is `dir` join the keep-set because upstream's
    /// probe compares full names (generator.c:408 `flist_find_ignore_dirness`
    /// -> `f_name_cmp`), so a same-named entry of another directory never
    /// protects a victim here.
    fn segment_scan_set(
        &self,
        dir: &Path,
        top_dir: bool,
        range: std::ops::Range<usize>,
    ) -> ScanSet {
        let keep = self.file_list[range]
            .iter()
            .map(FileEntry::path)
            .filter(|relative| relative.as_os_str() != "." && parent_dir(relative) == dir)
            .filter_map(|relative| relative.file_name())
            .map(normalize_filename_for_compare)
            .collect();
        let dir = dir.to_path_buf();
        let top_dirs = top_dir.then(|| dir.clone()).into_iter().collect();
        (
            std::iter::once((dir.clone(), keep)).collect(),
            vec![dir],
            top_dirs,
        )
    }

    /// Serial, leaf-granular deletion path used when `--max-delete` is set.
    ///
    /// The parallel path counts a doomed subdirectory as a single deletion and
    /// removes its subtree wholesale, so a directory holding N files costs one
    /// unit against the cap even though N+1 filesystem entries vanish. That
    /// undercount lets a small `--max-delete` value silently remove an
    /// unbounded number of files. This path walks every candidate depth-first
    /// in upstream reverse-sorted order and checks the cap before each
    /// individual removal, counting only successful deletions, mirroring
    /// upstream `delete.c:delete_item`/`delete_dir_contents`
    /// (`delete.c:307` guard, `delete.c:353` increment). Directory processing
    /// order is the same ascending `dirs_to_scan` order used elsewhere; the
    /// per-entry unlink and scan still route through the SEC-1.q2 sandbox
    /// helpers so the security posture is unchanged.
    #[allow(clippy::too_many_arguments)]
    fn delete_extraneous_files_capped<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        dest_dir: &Path,
        dir_children: &std::collections::HashMap<
            PathBuf,
            std::collections::HashSet<std::ffi::OsString>,
        >,
        mut dirs_to_scan: Vec<PathBuf>,
        #[cfg(unix)] top_dirs: &std::collections::HashSet<PathBuf>,
        deletion_chain: &filters::FilterChain,
        needs_perdir_merge: bool,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
        limit: u64,
        budget_used: u64,
        remember: bool,
    ) -> io::Result<(DeleteStats, u64, i32)> {
        let mut state = self.capped_delete_state(
            dest_dir,
            #[cfg(unix)]
            sandbox.map(std::sync::Arc::as_ref),
            #[cfg(unix)]
            None,
            limit,
            budget_used,
            writer,
        );

        #[cfg(unix)]
        let one_file_system = self.config.flags.one_file_system >= 1;
        #[cfg(not(unix))]
        let one_file_system = false;
        // The `-x` rule below is decided by the order the list names the
        // directories, which a component-wise path sort does not give:
        // upstream puts `a.b` before `a`.
        if one_file_system {
            let list_order = self.list_order();
            let mut keyed: Vec<(FileEntry, PathBuf)> = dirs_to_scan
                .into_iter()
                .map(|dir| (make_entry(&dir, true), dir))
                .collect();
            keyed.sort_by(|a, b| list_order(&a.0, &b.0));
            dirs_to_scan = keyed.into_iter().map(|(_, dir)| dir).collect();
        }

        // See plans_beside_passed_over(): in either order of `dirs_to_scan` a
        // directory's descendants follow it directly.
        let mut passed_over: Option<&Path> = None;
        for dir_relative in &dirs_to_scan {
            if is_below(dir_relative, passed_over) {
                continue;
            }
            // upstream: generator.c:356-357 - poke a keepalive at the start of
            // each per-directory scan, matching delete_in_dir()'s cadence
            // exactly on this serial path. A strict no-op unless --timeout is set.
            state.writer.maybe_send_keepalive_once_written()?;
            // upstream: generator.c:365-372 - a listing that failed earlier in
            // this pass stops deletion in every later directory.
            if state
                .receiver
                .io_error_blocks_deletion(state.io_err_bits, &mut *state.writer)
            {
                break;
            }
            // Stop scanning once the cap is exhausted: every further candidate
            // would only add to the skipped count, and upstream stops issuing
            // deletions the moment the limit is reached.
            let dest_path = if dir_relative.as_os_str() == "." {
                dest_dir.to_path_buf()
            } else {
                dest_dir.join(dir_relative)
            };
            // upstream: generator.c:377-387 delete_in_dir() - under `-x` a
            // directory on a filesystem no earlier top directory lives on is
            // not scanned at all, so nothing inside a foreign mount is deleted.
            #[cfg(unix)]
            if one_file_system {
                let boundary = self.enter_delete_dir(
                    dest_dir,
                    dir_relative,
                    &dest_path,
                    top_dirs.contains(dir_relative),
                );
                if boundary.is_none() {
                    continue;
                }
                state.boundary_dev = boundary.map(engine::delete::MountBoundary::new);
            }
            let Some(keep) = dir_children.get(dir_relative) else {
                continue;
            };

            // upstream: generator.c:451-456 - a name that is no directory is passed
            // over before delete_in_dir() would load its rules.
            let listing = state.scan_dir(dir_relative, &dest_path);
            let entries = match unless_no_directory(dir_relative, listing) {
                Ok(Some(entries)) => entries,
                Ok(None) => {
                    passed_over = Some(dir_relative);
                    continue;
                }
                Err(error) => {
                    state.report_list_failure(&dest_path, error);
                    continue;
                }
            };

            // Reload this destination directory's per-directory merge rules so
            // dir-merge self-exclusion and merge-driven excludes stay active,
            // mirroring the parallel worker.
            let mut local_chain = if needs_perdir_merge {
                let mut chain = deletion_chain.clone();
                chain.set_transfer_root(dest_dir.to_path_buf());
                chain.reload_for_directory(dest_dir, dir_relative)?;
                Some(chain)
            } else {
                None
            };

            // Collect the extraneous candidates that survive the keep-set and
            // filter rules, then visit them in upstream reverse-sorted order.
            let mut candidates: Vec<CappedCandidate> = Vec::new();
            for (name, is_dir, is_symlink) in entries {
                let normalized = normalize_filename_for_compare(&name);
                if keep.contains(&normalized) {
                    continue;
                }
                let rel_for_filter = child_path(dir_relative, &name);
                let allows = match &local_chain {
                    Some(chain) => chain.allows_deletion(&rel_for_filter, is_dir),
                    None => deletion_chain.allows_deletion(&rel_for_filter, is_dir),
                };
                if !allows {
                    debug_log!(
                        Del,
                        3,
                        "not deleting {} (protected by filter rule)",
                        rel_for_filter.display()
                    );
                    continue;
                }
                candidates.push(CappedCandidate {
                    name,
                    rel: rel_for_filter,
                    is_dir,
                    is_symlink,
                });
            }
            // upstream: delete_in_dir iterates the sorted dirlist in reverse.
            // Sort ascending with the full comparator (files before dirs at a
            // level) then reverse so the prefix deleted when the cap trips
            // matches upstream's traversal.
            sort_reverse_dirlist_by(&mut candidates, |c| (c.rel.as_path(), c.is_dir));

            let mut remembered = Vec::new();
            for candidate in candidates {
                let path = dest_path.join(&candidate.name);
                // upstream: generator.c:398-403 delete_in_dir() - a mount point
                // is passed over before the remember-or-delete choice, so a
                // delayed run reports it during the walk.
                match state.mount_check(&path, candidate.is_dir, candidate.is_symlink) {
                    MountCheck::Delete => {}
                    MountCheck::MountPoint => {
                        info_log!(
                            Mount,
                            1,
                            "cannot delete mount point: {}",
                            candidate.rel.display()
                        );
                        continue;
                    }
                    MountCheck::Unknown => continue,
                }
                // upstream: generator.c:412-416 - `delete_during == 2` hands the
                // candidate to remember_delete(), every other mode to
                // delete_item().
                if remember {
                    remembered.push(candidate);
                    continue;
                }
                state.delete_item(
                    &candidate.rel,
                    &path,
                    candidate.is_dir,
                    candidate.is_symlink,
                    true,
                    &mut match local_chain.as_mut() {
                        Some(chain) => DeletionFilter::PerDir(chain),
                        None => DeletionFilter::Flat(deletion_chain),
                    },
                )?;
            }
            if !remembered.is_empty() {
                self.delayed_capped_deletions
                    .borrow_mut()
                    .push(RememberedDir {
                        dir: dest_path,
                        chain: local_chain,
                        candidates: remembered,
                    });
            }
        }

        let CappedDeleteState {
            combined,
            skipped,
            io_err_bits,
            ..
        } = state;
        Ok((combined, skipped, io_err_bits))
    }

    /// The receiver's complete deletion tally: the `--delete` sweep plus the
    /// entries cleared to make room for a replacement.
    ///
    /// Upstream reports one set of counters because both sites bump the same
    /// `stats.deleted_*` globals; oc collects the make-room half separately
    /// (the obstacle sites run behind `&self`) and rejoins it here.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:350-365` - the single `stats.deleted_*` bump both paths reach
    pub(in crate::receiver) fn effective_del_stats(&self) -> DeleteStats {
        let mut stats = self.pending_del_stats;
        stats.merge(&self.make_room_delete_stats.get());
        stats
    }

    /// Empties the directory standing where a non-directory has to be written,
    /// so the caller's `rmdir` can complete. Returns `true` when the directory
    /// is now empty.
    ///
    /// This is the `DEL_RECURSE` half of upstream's obstacle removal.
    /// `atomic_create()` and the `DEL_FOR_FILE` site both compute
    /// `int del_opts = delete_mode || force_delete ? DEL_RECURSE : 0`, and
    /// `delete_item()` hands that straight to `delete_dir_contents()`. Without
    /// the flag the same call only probes emptiness, which is what the caller
    /// does when neither `--delete` nor `--force` is in effect.
    ///
    /// The children are removed through the delete pass's own per-entry
    /// decision, because upstream reaches them through the same
    /// `delete_dir_contents()`: it strips `DEL_MAKE_ROOM` before recursing
    /// (`delete.c:186-187`), so each child is itemized (`deleting NAME`),
    /// counted into the delete stats, backed up under `--backup`, and capped by
    /// `--max-delete` exactly like a delete-pass victim - while the directory
    /// node itself stays silent and uncounted because the caller's `rmdir` keeps
    /// `DEL_MAKE_ROOM` set (`delete.c:350`).
    ///
    /// The `--max-delete` counter continues upstream's global
    /// `stats.deleted_files`, and each child the cap refuses joins the run-wide
    /// `skipped_deletes`. A child directory that cannot be listed is reported
    /// and raises IOERR_GENERAL for the rest of the run, as `get_dirlist()`
    /// does, so later delete passes skip their deletions.
    ///
    /// Under `--one-file-system` a directory that is itself a mount point is
    /// left as it is and `Ok(false)` returned: it cannot be removed, so its
    /// files would be lost for nothing. rsync 3.5.2 empties it first.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:1995` / `generator.c:2963` - `delete_mode || force_delete ? DEL_RECURSE : 0`
    /// - `delete.c:294-301` - `delete_item()` calls `delete_dir_contents()` first
    /// - `delete.c:186-187` - `DEL_MAKE_ROOM` stripped for the recursion
    #[cfg(any(unix, windows))]
    pub(in crate::receiver) fn clear_obstacle_dir_contents<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        dest_dir: &Path,
        relative: &Path,
        path: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        writer: &mut W,
    ) -> io::Result<bool> {
        #[cfg(unix)]
        if self.may_be_mount_point(path) {
            return Ok(false);
        }
        let deletion_chain = self.delete_pass_chain(dest_dir)?;
        let mut state = CappedDeleteState {
            dest_dir,
            #[cfg(unix)]
            sandbox,
            #[cfg(unix)]
            boundary_dev: self.make_room_boundary(dest_dir, relative, path),
            links: self.dir_links(),
            limit: self.config.deletion.max_delete.unwrap_or(u64::MAX),
            deleted: u64::from(self.effective_del_stats().total()),
            skipped: 0,
            combined: DeleteStats::new(),
            io_err_bits: 0,
            emit_itemize: self.should_emit_itemize(),
            suppress_msg_deleted: self.config.deletion.suppress_msg_deleted,
            server_mode: !self.config.connection.client_mode,
            protocol: self.protocol.as_u8(),
            backup: self.config.flags.backup,
            backup_dir: self.config.backup_dir.clone(),
            backup_suffix: self.config.effective_backup_suffix().to_owned(),
            metadata_opts: self.build_metadata_options(),
            backup_dir_cache: Arc::clone(&self.backup_dir_cache),
            dry_run: self.config.flags.dry_run,
            receiver: self,
            writer,
        };
        let emptied =
            state.remove_dir_contents(relative, path, &mut DeletionFilter::Flat(deletion_chain))?;
        // upstream: delete.c:307-308 - a capped child bumps the same
        // `skipped_deletes` the delete sweeps do.
        self.add_skipped_deletes(state.skipped);
        let removed = state.combined;
        // upstream: `stats.deleted_files` is one global counter, so the entries
        // cleared to make room land in the same `--stats` breakdown and the same
        // NDX_DEL_STATS frame as a delete-pass victim.
        let mut total = self.make_room_delete_stats.get();
        total.merge(&removed);
        self.make_room_delete_stats.set(total);
        Ok(emptied)
    }
}

/// One extraneous destination entry awaiting a capped deletion decision.
#[derive(Debug)]
struct CappedCandidate {
    name: std::ffi::OsString,
    rel: PathBuf,
    is_dir: bool,
    is_symlink: bool,
}

/// The candidates one destination directory's `--delete-delay` scan remembered
/// for the serial executor, in the order they are to be removed.
///
/// `chain` is the directory's per-directory merge state at scan time, so the
/// replay recurses into a doomed subdirectory under the rules that selected it.
///
/// upstream: generator.c:224-245 `remember_delete()` records each candidate's
/// mode and name; generator.c:317-339 `do_delayed_deletions()` replays them.
#[derive(Debug)]
pub(in crate::receiver) struct RememberedDir {
    dir: PathBuf,
    chain: Option<filters::FilterChain>,
    candidates: Vec<CappedCandidate>,
}

/// What the `--one-file-system` check says about an entry to delete.
enum MountCheck {
    /// Nothing in the way of its removal.
    Delete,
    /// A mount point, which stays.
    MountPoint,
    /// It could not be stat'ed, so upstream's listing leaves it out.
    Unknown,
}

/// Mutable bookkeeping threaded through the recursive capped deletion walk.
struct CappedDeleteState<'w, W: ?Sized> {
    /// Deletion root. Anchors the Unix sandbox-anchored scan path and the
    /// per-victim backup-path computation on every platform.
    dest_dir: &'w Path,
    #[cfg(unix)]
    sandbox: Option<&'w fast_io::DirSandbox>,
    /// `--one-file-system` boundary device: that of the directory the pass is
    /// in, or the transfer root's outside the pass. A removal measured against
    /// another directory than its own enters nothing (`MountBoundary::within`).
    /// `Some` only when `-x` is active; a directory entry whose device differs
    /// is a mount point that must be preserved and pins its parent as
    /// non-empty. See [`crosses_mount_boundary`].
    #[cfg(unix)]
    boundary_dev: Option<engine::delete::MountBoundary>,
    /// Whether a symlink counts as the directory it points to.
    links: DirLinks,
    limit: u64,
    /// Successful deletions so far - the global cap counter
    /// (upstream `stats.deleted_files`).
    deleted: u64,
    /// Entries skipped because the cap was reached
    /// (upstream `skipped_deletes`).
    skipped: u64,
    combined: DeleteStats,
    io_err_bits: i32,
    emit_itemize: bool,
    suppress_msg_deleted: bool,
    /// `true` when this receiver is a server generator (`am_server`) and must
    /// forward deletions to the client as `MSG_DELETED` rather than render them.
    server_mode: bool,
    /// Negotiated protocol version, gating the `>= 29` `MSG_DELETED` path.
    protocol: u8,
    /// `--backup`: back up each file victim before unlinking it.
    backup: bool,
    /// `--backup-dir` destination (relative to the deletion root, or absolute).
    backup_dir: Option<PathBuf>,
    /// Effective backup suffix (`~` by default, `""` when `--backup-dir` is set).
    backup_suffix: String,
    /// Metadata policy applied to `--backup-dir` parent directories created for
    /// a victim (upstream `copy_valid_path` -> `set_file_attrs`).
    metadata_opts: MetadataOptions,
    /// Whether the session has made its `--backup-dir`.
    backup_dir_cache: Arc<engine::BackupDirCache>,
    /// `--dry-run`: report and count each victim without removing it.
    dry_run: bool,
    /// Routes the pass's notices the way every other receiver notice goes.
    receiver: &'w ReceiverContext,
    writer: &'w mut W,
}

impl<W: crate::writer::MsgInfoSender + ?Sized> CappedDeleteState<'_, W> {
    /// Lists the immediate children of `target_path` as
    /// `(name, is_dir, is_symlink)`. Under `-xx` a mount point is left out, so
    /// it is neither entered nor removed and does not mark `target_path` as
    /// non-empty: the `rmdir` of `target_path` meets it.
    ///
    /// upstream: flist.c:1778-1786 - `make_file()` drops it before it looks at
    /// any filter; a single `-x` lists it with `FLAG_MOUNT_DIR`.
    fn scan_dir(&self, relative: &Path, target_path: &Path) -> io::Result<Vec<ListedChild>> {
        let mut entries = read_dir_children(
            #[cfg(unix)]
            self.sandbox,
            self.dest_dir,
            relative,
            target_path,
            self.links,
        )?;
        if self.omits_mount_points() {
            entries.retain(|(name, is_dir, is_symlink)| {
                // An entry that cannot be looked up stays listed; the check
                // before its removal reports it.
                let unlisted =
                    self.is_unlisted_mount_point(&target_path.join(name), *is_dir, *is_symlink);
                if unlisted {
                    info_log!(
                        Mount,
                        1,
                        "[generator] skipping mount-point dir {}",
                        child_path(relative, name).display()
                    );
                }
                !unlisted
            });
        }
        Ok(entries)
    }

    /// Whether [`Self::scan_dir`] leaves out `path`: a directory on another
    /// filesystem. One that only a closed boundary refuses stays listed
    /// ([`engine::delete::MountBoundary::lists`]).
    fn is_unlisted_mount_point(&self, path: &Path, is_dir: bool, is_symlink: bool) -> bool {
        #[cfg(unix)]
        {
            matches!(
                self.bounded_dir_device(path, is_dir, is_symlink),
                Ok(Some((boundary, device))) if !boundary.lists(device)
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (path, is_dir, is_symlink);
            false
        }
    }

    /// Whether [`Self::scan_dir`] leaves out the mount points it meets.
    fn omits_mount_points(&self) -> bool {
        self.receiver.config.flags.one_file_system >= 2
    }

    /// Reports a directory listing that failed; a vanished directory is
    /// treated as empty.
    ///
    /// upstream: flist.c:2453-2462 `send_directory()`.
    fn report_list_failure(&mut self, path: &Path, error: io::Error) {
        let notices = DeleteNotice::list_failed(path, error).into_iter().collect();
        self.io_err_bits |=
            self.receiver
                .report_delete_notices(&mut *self.writer, self.dest_dir, notices);
    }

    /// Removes every child of `path` depth-first, leaving the directory node
    /// itself in place. Returns `true` when the directory ended up empty.
    ///
    /// This is upstream's `delete_dir_contents()` body: the children are
    /// visited in the reverse of the sorted dirlist order, and each one is
    /// removed through the same per-entry decision the delete pass uses, so a
    /// nested mount point, the `--max-delete` cap, and `--backup` all behave
    /// identically whichever caller peeled the directory.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:151-263` - `delete_dir_contents()`
    fn remove_dir_contents(
        &mut self,
        rel: &Path,
        path: &Path,
        filter: &mut DeletionFilter<'_>,
    ) -> io::Result<bool> {
        let mut children = match self.scan_dir(rel, path) {
            Ok(children) => children,
            // upstream: delete.c:169-173 - a directory that cannot be listed
            // counts as empty, so its own rmdir comes next and reports what it
            // meets.
            Err(error) => {
                self.report_list_failure(path, error);
                return Ok(true);
            }
        };
        sort_reverse_dirlist_by(&mut children, |child| (Path::new(&child.0), child.1));

        let guard = filter.enter(path)?;
        let mut all_removed = true;
        for (child_name, child_is_dir, child_is_symlink) in children {
            let child_rel = rel.join(&child_name);
            let child_path = path.join(&child_name);
            // upstream: delete.c:168-170 - get_dirlist() leaves out a child the
            // filters protect, which keeps the directory.
            if !filter.allows(&child_rel, child_is_dir) {
                all_removed = false;
                continue;
            }
            // upstream: delete.c:206-214 - a mount point is left alone and
            // keeps every directory above it.
            match self.mount_check(&child_path, child_is_dir, child_is_symlink) {
                MountCheck::Delete => {}
                MountCheck::MountPoint => {
                    debug_log!(
                        Del,
                        1,
                        "mount point, {}, pins parent directory",
                        child_rel.display()
                    );
                    all_removed = false;
                    continue;
                }
                // The rmdir of this directory finds what is still there.
                MountCheck::Unknown => continue,
            }
            // upstream: delete.c:232-240 - a subdirectory is emptied first.
            let emptied = !child_is_dir
                || child_is_symlink
                || self.remove_dir_contents(&child_rel, &child_path, filter)?;
            if !emptied {
                self.report_non_empty_dir(&child_rel);
                all_removed = false;
            }
            // upstream: delete.c:241-244 - `DEL_DIR_IS_EMPTY` skips
            // delete_item()'s own content check, so the rmdir is tried even on
            // a subdirectory that kept an entry: ENOTEMPTY names it a second
            // time (delete.c:368-372), any other error, such as EBUSY for a
            // mount point, fails the run.
            if !self.delete_entry(&child_rel, &child_path, child_is_dir, child_is_symlink)? {
                all_removed = false;
            }
        }
        filter.leave(guard);
        Ok(all_removed)
    }

    /// Removes one entry, dealing with a directory's contents first. Returns
    /// `true` when the entry was removed and `false` when it (or part of its
    /// subtree) was left in place.
    ///
    /// `recurse` is upstream's `DEL_RECURSE`: with it a directory is emptied,
    /// without it one that lists anything is kept. Either way a directory left
    /// non-empty is named, and is neither removed nor counted against the cap.
    ///
    /// upstream: delete.c:276-305 - `delete_item()` without
    /// `DEL_DIR_IS_EMPTY`; delete.c:173-178 - `delete_dir_contents()` only
    /// reports emptiness when `DEL_RECURSE` is not set.
    fn delete_item(
        &mut self,
        rel: &Path,
        path: &Path,
        is_dir: bool,
        is_symlink: bool,
        recurse: bool,
        filter: &mut DeletionFilter<'_>,
    ) -> io::Result<bool> {
        if is_dir && !is_symlink {
            let emptied = if recurse {
                self.remove_dir_contents(rel, path, filter)?
            } else {
                !self.dir_has_entries(rel, path)
            };
            if !emptied {
                self.report_non_empty_dir(rel);
                return Ok(false);
            }
        }
        self.delete_entry(rel, path, is_dir, is_symlink)
    }

    /// True when the directory at `path` lists at least one entry. A directory
    /// that cannot be read counts as empty: the `rmdir` that follows reports it.
    fn dir_has_entries(&self, rel: &Path, path: &Path) -> bool {
        self.scan_dir(rel, path)
            .is_ok_and(|children| !children.is_empty())
    }

    /// Removes one entry under the cap, without looking into a directory.
    ///
    /// upstream: delete.c:307-311 - guard before delete, `skipped_deletes++`
    /// once the limit is reached.
    fn delete_entry(
        &mut self,
        rel: &Path,
        path: &Path,
        is_dir: bool,
        is_symlink: bool,
    ) -> io::Result<bool> {
        if self.deleted >= self.limit {
            self.skipped = self.skipped.saturating_add(1);
            return Ok(false);
        }
        self.unlink_leaf(rel, path, is_dir && !is_symlink, is_symlink)
    }

    /// True when `path` is a directory on another filesystem than the
    /// `--one-file-system` boundary.
    ///
    /// upstream: flist.c:1778-1788 sets `FLAG_MOUNT_DIR` on such a dirlist
    /// entry; the delete pass never removes it.
    ///
    /// # Errors
    ///
    /// The `lstat` failed, so nothing is known about the entry and it must stay.
    fn is_mount_point(&self, path: &Path, is_dir: bool, is_symlink: bool) -> io::Result<bool> {
        #[cfg(unix)]
        {
            Ok(self
                .bounded_dir_device(path, is_dir, is_symlink)?
                .is_some_and(|(boundary, device)| crosses_mount_boundary(boundary, device)))
        }
        #[cfg(not(unix))]
        {
            let _ = (path, is_dir, is_symlink);
            Ok(false)
        }
    }

    /// The boundary and the device of `path`, or `None` when there is no
    /// boundary or `path` is not a directory.
    #[cfg(unix)]
    fn bounded_dir_device(
        &self,
        path: &Path,
        is_dir: bool,
        is_symlink: bool,
    ) -> io::Result<Option<(engine::delete::MountBoundary, u64)>> {
        let Some(boundary) = self.boundary_dev.filter(|_| is_dir && !is_symlink) else {
            return Ok(None);
        };
        let device = self.receiver.stat_dest_device(path, false)?;
        Ok(device.map(|device| (boundary, device)))
    }

    /// Whether the pass leaves the entry at `path` alone: a mount point, or an
    /// entry whose `lstat` failed, which is reported here.
    fn mount_check(&mut self, path: &Path, is_dir: bool, is_symlink: bool) -> MountCheck {
        match self.is_mount_point(path, is_dir, is_symlink) {
            Ok(false) => MountCheck::Delete,
            Ok(true) => MountCheck::MountPoint,
            Err(error) => {
                let notices = DeleteNotice::stat_failed(path, error).into_iter().collect();
                self.io_err_bits |=
                    self.receiver
                        .report_delete_notices(&mut *self.writer, self.dest_dir, notices);
                MountCheck::Unknown
            }
        }
    }

    /// Names a directory the pass could not empty, relative to the destination
    /// as upstream's generator knows it.
    ///
    /// upstream: delete.c:258-261 and delete.c:369-371 - an unconditional
    /// `rprintf(FINFO, ..)`, not counted and not an I/O error. rwrite() ignores
    /// the write result.
    fn report_non_empty_dir(&mut self, rel: &Path) {
        self.receiver.report_non_empty_dir(self.writer, rel);
    }

    /// Issues the actual removal for one leaf, updates the stats/itemize on
    /// success, and applies the receiver's error policy on failure. Returns
    /// `true` on a successful (or vanished) removal.
    fn unlink_leaf(
        &mut self,
        rel: &Path,
        path: &Path,
        is_dir: bool,
        is_symlink: bool,
    ) -> io::Result<bool> {
        let mode = self.receiver.captures_victim_modes().then(|| {
            victim_mode(
                true,
                #[cfg(unix)]
                self.sandbox,
                self.dest_dir,
                rel,
                path,
                is_dir,
                is_symlink,
            )
        });
        let result = self.raw_unlink(rel, path, is_dir);
        match result {
            Ok(()) => {
                // upstream: log.c:1207-1211 log_delete() - written as each entry
                // goes, so a run that ends early has logged what it deleted.
                // The contents of a directory cleared to make room are logged
                // too, as delete.c:186 strips DEL_MAKE_ROOM before it recurses.
                // The directory itself (delete.c:351) is removed by the caller
                // and never gets here.
                if let Some(mode) = mode {
                    self.receiver.record_daemon_log_deletions([&DeletedEntry {
                        rel: rel.to_path_buf(),
                        is_dir,
                        is_symlink,
                        mode,
                        removal: Removal::Removed,
                    }]);
                }
                self.deleted = self.deleted.saturating_add(1);
                if is_dir {
                    self.combined.dirs = self.combined.dirs.saturating_add(1);
                } else if is_symlink {
                    self.combined.symlinks = self.combined.symlinks.saturating_add(1);
                } else {
                    self.combined.files = self.combined.files.saturating_add(1);
                }
                // upstream: log.c:log_delete() emits one line per deleted item -
                // forwarded as MSG_DELETED on a server generator, rendered
                // directly otherwise.
                if !(self.server_mode && self.protocol >= 29 && self.suppress_msg_deleted) {
                    emit_delete_notification(
                        self.writer,
                        rel,
                        is_dir,
                        self.server_mode,
                        self.protocol,
                        self.emit_itemize,
                    );
                }
                Ok(true)
            }
            // upstream: delete.c:369-378 - ENOENT counts as removed; any other
            // failure is reported and the pass moves on.
            Err(failure) => Ok(self
                .receiver
                .report_delete_failure(self.writer, rel, &failure)
                == DeleteVerdict::Vanished),
        }
    }

    /// Performs the rmdir (directory) or backup-then-unlink (file) removal for
    /// one leaf, anchored through the sandbox helper on Unix.
    ///
    /// A file victim is first backed up when `--backup` is set (upstream
    /// delete.c:323-346); directories are never backed up here.
    fn raw_unlink(&self, rel: &Path, path: &Path, is_dir: bool) -> Result<(), DeleteFailure> {
        // upstream: syscall.c:1240-1242 do_unlink() and syscall.c:1951-1953
        // do_rmdir() return 0 without touching the filesystem under dry_run.
        if self.dry_run {
            return Ok(());
        }
        #[cfg(unix)]
        {
            if is_dir {
                return remove_single_dir(self.sandbox, self.dest_dir, rel, path);
            }
            super::backup::remove_file_victim(
                self.backup,
                self.backup_dir.as_deref(),
                &self.backup_suffix,
                path,
                rel,
                self.dest_dir,
                self.sandbox,
                &self.metadata_opts,
                &self.backup_dir_cache,
            )
        }
        #[cfg(not(unix))]
        {
            if is_dir {
                remove_single_dir(self.dest_dir, rel, path)
            } else {
                super::backup::remove_file_victim(
                    self.backup,
                    self.backup_dir.as_deref(),
                    &self.backup_suffix,
                    path,
                    self.dest_dir,
                    &self.metadata_opts,
                    &self.backup_dir_cache,
                )
            }
        }
    }
}

/// Whether a destination directory sits on a different filesystem than the
/// transfer root, i.e. is a mount point that `--one-file-system` must protect.
///
/// Pure device-id comparison, dependency-inverted from the `lstat` call site so
/// the mount-boundary decision is unit-testable with synthetic `st_dev` values
/// (mounting a real filesystem in a test is impractical). A `true` result means
/// the entry crosses the boundary and must be preserved; a `false` result means
/// it is on the same filesystem and is an ordinary deletion candidate.
///
/// # Upstream Reference
///
/// - `flist.c:1592` - `one_file_system && st.st_dev != filesystem_dev` sets
///   `FLAG_MOUNT_DIR` on the dest dirlist entry.
/// - `generator.c:398` - `delete_in_dir()` skips a `FLAG_MOUNT_DIR` directory.
#[cfg(unix)]
fn crosses_mount_boundary(boundary: engine::delete::MountBoundary, entry_dev: u64) -> bool {
    !boundary.admits(entry_dev)
}

/// Tests for the server-vs-local routing of a deletion notification, encoding
/// the upstream `log.c:1146-1154` gate: a server generator at protocol >= 29
/// forwards the raw name (dir bytes + trailing NUL) as MSG_DELETED and prints
/// nothing locally; every other side renders `deleting %n` directly.
#[cfg(test)]
mod emit_notification_tests {
    use super::*;
    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, init};

    /// Records the frames a receiver would put on the wire.
    #[derive(Default)]
    struct RecordingWriter {
        deleted: Vec<Vec<u8>>,
        info: Vec<Vec<u8>>,
    }

    impl crate::writer::MsgInfoSender for RecordingWriter {
        fn send_msg_deleted(&mut self, data: &[u8]) -> io::Result<()> {
            self.deleted.push(data.to_vec());
            Ok(())
        }
        fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
            self.info.push(data.to_vec());
            Ok(())
        }
    }

    fn del_events() -> Vec<String> {
        drain_events()
            .into_iter()
            .filter_map(|e| match e {
                DiagnosticEvent::Info {
                    flag: InfoFlag::Del,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn server_generator_forwards_msg_deleted_not_local_print() {
        let mut cfg = VerbosityConfig::default();
        cfg.info.del = 1;
        init(cfg);
        let _ = drain_events();

        let mut w = RecordingWriter::default();
        // server_mode=true, proto 32: file -> raw name, dir -> name + NUL.
        emit_delete_notification(&mut w, Path::new("foo"), false, true, 32, false);
        emit_delete_notification(&mut w, Path::new("sub/bar"), true, true, 32, false);

        assert_eq!(w.deleted, vec![b"foo".to_vec(), b"sub/bar\0".to_vec()]);
        // Server prints nothing locally: the client renders from the wire.
        assert!(w.info.is_empty());
        assert!(
            del_events().is_empty(),
            "server must not emit local Del lines"
        );
    }

    /// The delete pass runs in upstream's generator, so a `--max-alloc`
    /// refusal there must carry the `[generator]` tag and the
    /// `realloc_xbuf()` site rsync 3.5.2 prints, and map to `RERR_MALLOC`.
    /// A wrong tag misattributes the failing process in the client's stderr.
    #[test]
    fn msg_deleted_budget_refusal_matches_upstream_generator_line() {
        let mut budget = MsgDeletedBudget { used: 0, limit: 16 };
        let mut w = RecordingWriter::default();
        budget
            .emit(&mut w, Path::new("a"), false, true, 32, false, false)
            .expect("5 queued bytes stay under the 16-byte ceiling");
        let err = budget
            .emit(
                &mut w,
                Path::new("0123456789"),
                false,
                true,
                32,
                false,
                false,
            )
            .expect_err("queue growth past --max-alloc must be refused");

        assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
        let refusal = err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<protocol::MallocFailure>())
            .expect("refusal must carry the RERR_MALLOC marker");
        assert_eq!(
            refusal.0,
            "[generator] exceeded --max-alloc=16 setting (file=ifuncs.h, line=30)"
        );
        assert_eq!(w.deleted, vec![b"a".to_vec()]);
    }

    #[test]
    fn local_receiver_renders_directly_no_frame() {
        let mut cfg = VerbosityConfig::default();
        cfg.info.del = 1;
        init(cfg);
        let _ = drain_events();

        let mut w = RecordingWriter::default();
        // server_mode=false: local/client receiver renders "deleting %n".
        emit_delete_notification(&mut w, Path::new("foo"), false, false, 32, false);
        emit_delete_notification(&mut w, Path::new("bar"), true, false, 32, false);

        assert!(w.deleted.is_empty(), "a local receiver sends no wire frame");
        assert_eq!(
            del_events(),
            vec!["deleting foo".to_owned(), "deleting bar/".to_owned()]
        );
    }

    /// The `-i` itemize row (`*deleting`) renders the name through upstream
    /// `%n`, so a directory carries a trailing slash exactly like the plain
    /// `deleting %n` line. Regression for the remote-pull `*deleting` rows,
    /// which dropped the directory slash (`*deleting   d` vs `*deleting   d/`).
    #[test]
    fn itemize_row_appends_directory_trailing_slash() {
        let mut cfg = VerbosityConfig::default();
        cfg.info.del = 1;
        init(cfg);
        let _ = drain_events();

        let mut w = RecordingWriter::default();
        // A pre-29 server frames the row as MSG_INFO, so the writer observes
        // it: file has no slash, dir has one.
        emit_delete_notification(&mut w, Path::new("stale.txt"), false, true, 28, true);
        emit_delete_notification(&mut w, Path::new("stale_dir"), true, true, 28, true);

        assert_eq!(
            w.info,
            vec![
                b"*deleting   stale.txt\n".to_vec(),
                b"*deleting   stale_dir/\n".to_vec(),
            ],
        );
    }

    /// A client receiver under `-i` renders the itemized `*deleting` row ONLY;
    /// it must NOT also emit the plain `deleting %n` Del line. Upstream
    /// `log.c:1199-1203` picks one FCLIENT format
    /// (`stdout_format_has_o_or_i ? stdout_format : "deleting %n"`) and calls
    /// `log_formatted()` once, never both. Regression for the remote-pull
    /// double-log where each deletion printed as both `*deleting NAME` and
    /// `deleting NAME` under `-vi` (delayed `--delete-delay`/`--delete-after`
    /// and immediate paths share this emitter).
    #[test]
    fn itemize_suppresses_plain_deleting_line() {
        let mut cfg = VerbosityConfig::default();
        cfg.info.del = 1;
        init(cfg);
        let _ = drain_events();

        let mut w = RecordingWriter::default();
        // Pre-29 server, itemize active, at -v (Del level 1): the plain line
        // would fire if not suppressed by the itemize branch.
        emit_delete_notification(&mut w, Path::new("stale.txt"), false, true, 28, true);
        emit_delete_notification(&mut w, Path::new("stale_dir"), true, true, 28, true);

        assert_eq!(
            w.info,
            vec![
                b"*deleting   stale.txt\n".to_vec(),
                b"*deleting   stale_dir/\n".to_vec(),
            ],
        );
        assert!(
            del_events().is_empty(),
            "itemize must not also emit the plain `deleting` line",
        );
    }

    #[test]
    fn protocol_below_29_falls_back_to_local_render() {
        let mut cfg = VerbosityConfig::default();
        cfg.info.del = 1;
        init(cfg);
        let _ = drain_events();

        let mut w = RecordingWriter::default();
        // upstream: log.c:1146 - the MSG_DELETED path requires protocol >= 29.
        emit_delete_notification(&mut w, Path::new("foo"), false, true, 28, false);

        assert!(w.deleted.is_empty(), "proto 28 must not send MSG_DELETED");
        assert_eq!(del_events(), vec!["deleting foo".to_owned()]);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// WHY: only the directories below a passed-over name are spared. `a.b` and
    /// `ab` share its first letters but are directories of their own, and a
    /// comparison as text would put `a.b` between `a` and `a/x`. A failure below
    /// a passed-over name must not end the run, and one beside it must.
    #[test]
    fn only_plans_below_a_passed_over_name_are_dropped() {
        let left = |passed_over: &[&str]| {
            let mut dirs: Vec<PathBuf> = ["ab", "a/x/y", "a.b", "a", "a/x", "a.b/x", "."]
                .iter()
                .map(PathBuf::from)
                .collect();
            dirs.sort_unstable();
            let planned = dirs
                .into_iter()
                .map(|dir| {
                    let failed = io::Error::other(dir.to_str().expect("a UTF-8 name"));
                    let skip = passed_over.iter().any(|name| dir == Path::new(name));
                    (dir, if skip { Ok(None) } else { Err(failed) })
                })
                .collect();
            plans_beside_passed_over(planned)
                .into_iter()
                .map(|plan| plan.err().expect("every plan failed").to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(left(&[]), [".", "a", "a/x", "a/x/y", "a.b", "a.b/x", "ab"]);
        assert_eq!(left(&["a"]), [".", "a.b", "a.b/x", "ab"]);
        assert_eq!(left(&["a/x"]), [".", "a", "a.b", "a.b/x", "ab"]);
        assert_eq!(left(&["a", "a.b"]), [".", "ab"]);
    }

    /// Mount-point data-loss protection: under `--one-file-system` the delete
    /// pass must never remove a destination directory that lives on a different
    /// filesystem than the transfer root. Deleting such an entry would recurse
    /// across the mount boundary and destroy a mounted filesystem that is absent
    /// from the source flist - the exact `rsync -ax --delete` data-loss upstream
    /// guards against ("cannot delete mount point").
    ///
    /// The boundary decision is a pure `st_dev` comparison so it can be verified
    /// with synthetic device ids without mounting a real filesystem: an entry on
    /// the boundary device is an ordinary deletion candidate; an entry on any
    /// other device is a mount point that must be preserved.
    ///
    /// upstream: flist.c:1778 (`st.st_dev != filesystem_dev` -> FLAG_MOUNT_DIR),
    /// generator.c:398 (delete_in_dir skips it).
    #[test]
    fn mount_boundary_predicate_preserves_foreign_device_entries() {
        const ROOT_DEV: u64 = 0x10;

        // Same device as the transfer root: on-filesystem, safe to delete.
        assert!(
            !crosses_mount_boundary(engine::delete::MountBoundary::new(ROOT_DEV), ROOT_DEV),
            "an entry on the transfer-root device must remain deletable",
        );

        // Different device: a mounted filesystem the delete pass must preserve.
        assert!(
            crosses_mount_boundary(engine::delete::MountBoundary::new(ROOT_DEV), 0x20),
            "an entry on a foreign device is a mount point and must be preserved",
        );
        assert!(
            crosses_mount_boundary(engine::delete::MountBoundary::new(ROOT_DEV), 0),
            "device 0 still differs from the boundary and must be preserved",
        );
    }

    fn entry(rel: &str, is_dir: bool) -> DeletedEntry {
        DeletedEntry {
            rel: PathBuf::from(rel),
            is_dir,
            is_symlink: false,
            mode: if is_dir { 0o040_000 } else { 0o100_000 },
            removal: Removal::Removed,
        }
    }

    fn rels(entries: &[DeletedEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| e.rel.to_string_lossy().into_owned())
            .collect()
    }

    /// #517: within a single directory the deletion stream comes out in
    /// descending `f_name_cmp` order (upstream `generator.c:delete_in_dir()`
    /// iterates its ascending-sorted dirlist in reverse). Verified against
    /// `rsync 3.4.4 -rii --delete` on a flat directory of five files, which
    /// emits `z, m, c, b, a`.
    #[test]
    fn order_deletions_single_dir_is_descending() {
        // Supplied scrambled to prove ordering does not depend on input order.
        let entries = vec![
            entry("m.txt", false),
            entry("a.txt", false),
            entry("z.txt", false),
            entry("c.txt", false),
            entry("b.txt", false),
        ];
        let ordered = order_deletions_upstream(entries);
        assert_eq!(
            rels(&ordered),
            vec!["z.txt", "m.txt", "c.txt", "b.txt", "a.txt"],
        );
    }

    /// #517: directories are processed in ascending `f_name_cmp` order (the
    /// generator visits the file list ascending, one `delete_in_dir()` per
    /// directory), and within each the entries descend. An *empty* doomed
    /// subdir in the root's group is a single line in the root scan.
    /// Models the `rsync 3.4.4 -rii --delete` layout:
    ///   root: `root_extra.txt`, empty doomed dir `doomed`, kept dir `keep`
    ///   keep/: `extra1.txt`, `extra2.txt`
    /// which upstream emits as:
    ///   doomed/, root_extra.txt, keep/extra2.txt, keep/extra1.txt
    #[test]
    fn order_deletions_dirs_ascending_entries_descending() {
        let entries = vec![
            entry("keep/extra1.txt", false),
            entry("root_extra.txt", false),
            entry("keep/extra2.txt", false),
            entry("doomed", true),
        ];
        let ordered = order_deletions_upstream(entries);
        assert_eq!(
            rels(&ordered),
            vec![
                "doomed",
                "root_extra.txt",
                "keep/extra2.txt",
                "keep/extra1.txt",
            ],
        );
    }

    /// A non-empty doomed directory recorded with its descendants (as the
    /// parallel worker now does via `record_doomed_dir_descendants`) is
    /// emitted depth-first: each child before the directory itself, with the
    /// directory processed before a lexically-earlier top-level file.
    /// Mirrors `rsync 3.4.4 -ri --delete` on a dest holding `stale.txt` plus
    /// `stale_dir/inner.txt`, which emits:
    ///   deleting stale_dir/inner.txt
    ///   deleting stale_dir/
    ///   deleting stale.txt
    /// upstream: delete.c:183-246 delete_dir_contents() logs each child before
    /// the enclosing directory (delete.c:350-353 delete_item->log_delete).
    #[test]
    fn order_deletions_recurses_children_before_directory() {
        let entries = vec![
            entry("stale.txt", false),
            entry("stale_dir", true),
            entry("stale_dir/inner.txt", false),
        ];
        let ordered = order_deletions_upstream(entries);
        assert_eq!(
            rels(&ordered),
            vec!["stale_dir/inner.txt", "stale_dir", "stale.txt"],
        );
    }

    /// Nested doomed subdirectories recurse depth-first: the deepest entries
    /// drain first, each directory after its own contents. upstream:
    /// delete.c:215-230 recurses `delete_dir_contents()` into a child dir
    /// before `delete_item()` removes and logs it.
    #[test]
    fn order_deletions_recurses_nested_subdirs_depth_first() {
        let entries = vec![
            entry("stale_dir", true),
            entry("stale_dir/mid.txt", false),
            entry("stale_dir/sub", true),
            entry("stale_dir/sub/deep.txt", false),
        ];
        let ordered = order_deletions_upstream(entries);
        // Within stale_dir the reverse-dirlist walk visits `sub` (a dir, so it
        // sorts after the file) before `mid.txt`; `sub` expands to `deep.txt`
        // then itself; finally the top directory.
        assert_eq!(
            rels(&ordered),
            vec![
                "stale_dir/sub/deep.txt",
                "stale_dir/sub",
                "stale_dir/mid.txt",
                "stale_dir",
            ],
        );
    }

    /// `record_doomed_dir_descendants` records every descendant of a doomed
    /// directory (files and nested subdirs), flagging directories, so the
    /// parallel delete pass can itemize each removed child. The directory
    /// itself is recorded by the caller, not here.
    #[test]
    fn record_doomed_dir_descendants_records_the_whole_subtree() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let stale = base.join("stale_dir");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join("inner.txt"), b"x").unwrap();
        let sub = stale.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("deep.txt"), b"y").unwrap();

        let mut out = Vec::new();
        record_doomed_dir_descendants(
            None,
            base,
            Path::new("stale_dir"),
            &stale,
            DirLinks::Refuse,
            false,
            &mut DeletionFilter::Flat(&filters::FilterChain::empty()),
            &mut Vec::new(),
            &mut out,
        )
        .unwrap();

        let mut got: Vec<String> = out
            .iter()
            .map(|e| e.rel.to_string_lossy().into_owned())
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                "stale_dir/inner.txt".to_string(),
                "stale_dir/sub".to_string(),
                "stale_dir/sub/deep.txt".to_string(),
            ],
        );
        let sub_entry = out
            .iter()
            .find(|e| e.rel == Path::new("stale_dir/sub"))
            .expect("subdir recorded");
        assert!(
            sub_entry.is_dir,
            "a nested directory must be flagged is_dir"
        );
        let inner = out
            .iter()
            .find(|e| e.rel == Path::new("stale_dir/inner.txt"))
            .expect("file recorded");
        assert!(!inner.is_dir, "a file must not be flagged is_dir");
    }

    /// The ordering is deterministic: two independently shuffled inputs
    /// yield the identical sequence. This is the core #517 property -
    /// `HashMap`-keyed scan order must not leak into the emitted
    /// `deleting`/`*deleting` stream.
    #[test]
    fn order_deletions_is_deterministic() {
        let build = || {
            vec![
                entry("dir/b", false),
                entry("z_top", false),
                entry("dir/a", false),
                entry("a_top", false),
                entry("dir/sub", true),
                entry("dir/c", false),
            ]
        };
        let first = order_deletions_upstream(build());
        let mut shuffled = build();
        shuffled.reverse();
        let second = order_deletions_upstream(shuffled);
        assert_eq!(rels(&first), rels(&second));
        // And the concrete order: root group descending (z_top, a_top),
        // then dir group descending (sub is a dir so sorts after files -
        // ascending [a, b, c, sub] reversed = sub, c, b, a).
        assert_eq!(
            rels(&first),
            vec!["z_top", "a_top", "dir/sub", "dir/c", "dir/b", "dir/a",],
        );
    }
}
