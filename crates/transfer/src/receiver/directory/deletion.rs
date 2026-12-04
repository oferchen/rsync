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

use super::delete_failure::{DeleteFailure, DeleteStep, DeleteVerdict, classify};
use super::normalize_filename_for_compare;
use crate::receiver::ReceiverContext;

/// Upstream `MAXPATHLEN` (`rsync.h`): a deleted name is only sent as a
/// `MSG_DELETED` frame when `len < MAXPATHLEN` (`log.c:866`); longer names fall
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
/// - `log.c:845-875` - `log_delete()`: `am_server && protocol_version >= 29 &&
///   len < MAXPATHLEN` emits `send_msg(MSG_DELETED, fname, len, ...)`, otherwise
///   `log_formatted(FCLIENT, "deleting %n" | stdout_format, ...)`.
/// - `log.c:867-868` - a directory bumps `len` to include its trailing NUL.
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
            // upstream: log.c:952-953 - a directory carries a trailing NUL so
            // the reader (io.c:1642) can distinguish it from a regular file.
            let mut payload = name;
            if is_dir {
                payload.push(0);
            }
            let _ = writer.send_msg_deleted(&payload);
            return;
        }
    }
    // upstream: log.c:953-959 - a local/client receiver renders exactly ONE
    // FCLIENT line via log_formatted(): the itemized "%i %n" form when
    // --itemize-changes is active (stdout_format_has_o_or_i), otherwise the
    // plain "deleting %n". The two forms are mutually exclusive, never both.
    // `%n` (log.c:633-641) appends a trailing slash for a directory, so both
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
                    return Err(protocol::malloc_failure(format!(
                        "[receiver] exceeded --max-alloc={} setting (file=io.c, line=1190)",
                        self.limit
                    )));
                }
                self.used = next;
            }
        }
        emit_delete_notification(writer, rel, is_dir, server_mode, protocol, emit_itemize);
        Ok(())
    }
}

/// Returns the on-the-wire bytes of a deletion-root-relative name, matching the
/// raw `fname` upstream passes to `send_msg(MSG_DELETED, ...)` (`log.c:954`).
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
    /// success but neither logs nor counts the entry (delete.c:241, :268-269).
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
/// upstream: delete.c:243-255 - `stats.deleted_*` per removed type.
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
/// - `delete.c:80-109 delete_dir_contents()` - recurse into a doomed dir,
///   logging each descendant before the enclosing directory
/// - `generator.c:2328` generate_files loop - one delete_in_dir() per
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
        let parent = e.rel.parent().map(Path::to_path_buf).unwrap_or_default();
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
/// upstream: generator.c:364-368.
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

/// Records every descendant of a doomed directory as its own [`DeletedEntry`]
/// so the parallel delete pass itemizes each removed child, not just the
/// directory. Read-only: the caller performs the actual (wholesale) removal.
/// Entries may be pushed in any order - [`order_deletions_upstream`] re-derives
/// upstream's children-before-directory emission order from the rel paths.
///
/// # Upstream Reference
///
/// - `delete.c:80-109 delete_dir_contents()` - recurses into a doomed
///   directory; a subdirectory is expanded before it is itself deleted.
/// - `delete.c:178-181 delete_item()` -> `log.c:845 log_delete()` - one
///   `deleting` line per removed entry.
/// - `delete.c:108-110` - get_dirlist() leaves out a child the filters
///   protect, which keeps its directory. `allows` is that check; such a child
///   is not recorded, and every directory it keeps lands in `kept`.
///
/// - `delete.c:109` with `flist.c:2373-2385` - a directory whose
///   get_dirlist() fails lists as empty, so its rmdir meets `ENOTEMPTY` and
///   it keeps its parents. The failure lands in `failures` for the caller to
///   report.
///
/// Returns whether the subtree holds nothing the filters keep and every
/// directory in it could be listed, so it may be removed wholesale.
#[allow(clippy::too_many_arguments)]
fn record_doomed_dir_descendants(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    rel: &Path,
    path: &Path,
    capture_mode: bool,
    filter: &mut DeletionFilter<'_>,
    kept: &mut Vec<PathBuf>,
    out: &mut Vec<DeletedEntry>,
    failures: &mut Vec<ListingFailure>,
) -> bool {
    let children = match read_dir_children(
        #[cfg(unix)]
        sandbox,
        dest_dir,
        rel,
        path,
    ) {
        Ok(children) => children,
        // upstream: flist.c:2378-2382 - a vanished directory is skipped
        // silently.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        Err(error) => {
            failures.push(ListingFailure {
                path: path.to_path_buf(),
                error,
            });
            return false;
        }
    };
    let guard = filter.enter(path);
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
                capture_mode,
                filter,
                kept,
                out,
                failures,
            )
        {
            kept.push(child_rel);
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
    emptied
}

/// A destination directory the delete pass could not list.
///
/// upstream: flist.c:2384-2385 - `io_error |= IOERR_GENERAL` and
/// `rsyserr(FERROR_XFER, errno, "opendir %s failed", full_fname(fbuf))`.
#[derive(Debug)]
pub(in crate::receiver) struct ListingFailure {
    /// The directory, as an absolute destination path.
    pub(in crate::receiver) path: PathBuf,
    /// Why it could not be listed.
    pub(in crate::receiver) error: io::Error,
}

/// The deletion filter a doomed subtree is judged by.
///
/// upstream: delete.c:105 - delete_dir_contents() calls push_local_filters()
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
    fn enter(&mut self, path: &Path) -> Option<filters::DirFilterGuard> {
        match self {
            Self::PerDir(chain) => chain.enter_directory(path).ok(),
            Self::Flat(_) => None,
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
/// upstream: delete.c:141-180 delete_dir_contents() deletes each listed child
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
        let removal = if victim.is_dir && kept.contains(&victim.rel) {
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
/// on the entry that caused it.
///
/// upstream: delete.c:198-209 - delete_item() empties the directory through
/// delete_dir_contents() and removes it only when that left it empty.
fn remove_doomed_dir(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    rel: &Path,
    path: &Path,
    subtree: &mut Vec<DeletedEntry>,
    backup: &VictimBackupPolicy<'_>,
) -> Option<Removal> {
    let already_attempted = !backup.enabled && {
        // SEC-1.q2 audit row #6
        #[cfg(unix)]
        let wholesale =
            fast_io::recursive_unlinkat_via_sandbox_or_fallback(sandbox, dest_dir, rel, path);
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

/// Lists the immediate children of a directory as `(name, is_dir, is_symlink)`,
/// routing through the sandbox-anchored listing on Unix (SEC-1.q2 audit row #5)
/// and falling back to `std::fs::read_dir` otherwise. `dest_dir`/`rel` are the
/// sandbox base and the base-relative path of `path`; `rel == "."` lists the
/// base itself.
fn read_dir_children(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    rel: &Path,
    path: &Path,
) -> io::Result<Vec<(std::ffi::OsString, bool, bool)>> {
    let mut out = Vec::new();
    #[cfg(unix)]
    {
        let scan_rel: &Path = if rel.as_os_str() == "." {
            Path::new("")
        } else {
            rel
        };
        let iter = fast_io::read_dir_via_sandbox_or_fallback(sandbox, dest_dir, scan_rel, path)?;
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
        let _ = (dest_dir, rel);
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
    /// upstream: generator.c:399-432 `do_delete_pass()`.
    WholeList,
    /// One destination directory, checked against the names of
    /// `file_list[range]` - the directory's complete INC_RECURSE sub-list.
    ///
    /// upstream: generator.c:2866-2884 runs `delete_in_dir()` for the sub-list's
    /// parent as the sub-list becomes `cur_flist`, and generator.c:347
    /// `flist_find_ignore_dirness(cur_flist, fp)` scopes the keep-set probe to
    /// that one list.
    Dir {
        /// Destination-relative directory (`.` for the transfer root).
        dir: &'a Path,
        /// Flat `file_list` range of the directory's sub-list.
        range: std::ops::Range<usize>,
    },
}

/// Keep-sets keyed by destination directory, and the sorted directories to
/// scan.
type ScanSet = (
    std::collections::HashMap<PathBuf, std::collections::HashSet<std::ffi::OsString>>,
    Vec<PathBuf>,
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
    /// upstream: delete.c:178-180 and :260-267.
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
    /// Returns `(stats, io_error_bits, victims)`.
    pub(in crate::receiver) fn delete_extraneous_files<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
    ) -> io::Result<(DeleteStats, i32, Vec<DeletedEntry>)> {
        // upstream: delete.c:217 - one global `stats.deleted_files`, so the
        // entries already cleared to make room count against the cap.
        let budget_used = u64::from(self.make_room_delete_stats.get().total());
        let (stats, skipped, io_bits, victims) = self.run_delete_scan(
            dest_dir,
            #[cfg(unix)]
            sandbox,
            writer,
            false,
            &DeleteScope::WholeList,
            budget_used,
        )?;
        self.add_skipped_deletes(skipped);
        Ok((stats, io_bits, victims))
    }

    /// Adds deletions the cap refused to the run-wide `skipped_deletes`.
    ///
    /// upstream: delete.c:217-218 - `skipped_deletes++`.
    pub(in crate::receiver) fn add_skipped_deletes(&self, skipped: u64) {
        self.skipped_deletes
            .set(self.skipped_deletes.get() + skipped);
    }

    /// Reports the deletions `--max-delete` refused, once, after the last
    /// deletion of the run, and returns the `io_error` bits that report sets.
    ///
    /// upstream: generator.c:2996-3001 - one `FWARNING` for the run's total
    /// `skipped_deletes`, then `io_error |= IOERR_DEL_LIMIT` so the run exits
    /// `RERR_DEL_LIMIT` (25). `rwrite()` prints it on a client and frames it as
    /// `MSG_WARNING` on a server (log.c:357-366), so a push reports it too.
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
    /// upstream: generator.c:192 `remember_delete()` records each doomed entry
    /// into the delete-delay buffer from inside `delete_in_dir()` while the
    /// destination `.rsync-filter` merge files are in their DURING-time state;
    /// only the physical unlink is postponed to `do_delayed_deletions()`
    /// (generator.c:2419). Deciding here - not at flush time - keeps the victim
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
    /// upstream: generator.c:2462 `do_delayed_deletions()` runs after the whole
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
        let sandbox_ref = sandbox.map(|arc| arc.as_ref());
        let mut stats = DeleteStats::new();
        let mut removed = Vec::new();
        let emit_itemize = self.should_emit_itemize();
        let server_mode = !self.config.connection.client_mode;
        let protocol = self.protocol.as_u8();
        let suppress_msg_deleted = self.config.deletion.suppress_msg_deleted;
        let mut msg_budget = MsgDeletedBudget::new();
        // upstream: backup.c:copy_valid_path - a --backup-dir victim's parent
        // tree inherits attrs from its source dir; built once for the pass.
        let metadata_opts = self.build_metadata_options();
        for entry in victims {
            let path = dest_dir.join(&entry.rel);
            // upstream: syscall.c:848-850 do_unlink() and syscall.c:1598-1600
            // do_rmdir() return 0 under dry_run, so delete_item() logs and
            // counts the victim without removing it.
            let removal = if self.config.flags.dry_run {
                Some(Removal::Removed)
            } else if entry.is_dir {
                let (descendants, top) = self.replay_dir_victim(
                    #[cfg(unix)]
                    sandbox_ref,
                    dest_dir,
                    &entry.rel,
                    &path,
                    &metadata_opts,
                    writer,
                );
                for descendant in &descendants {
                    if descendant.is_removed() {
                        count_deletion(&mut stats, descendant.is_dir, descendant.is_symlink);
                        msg_budget.emit(
                            writer,
                            &descendant.rel,
                            descendant.is_dir,
                            server_mode,
                            protocol,
                            emit_itemize,
                            suppress_msg_deleted,
                        )?;
                    } else {
                        self.report_removal(writer, &descendant.rel, &descendant.removal);
                    }
                }
                top
            } else {
                // upstream: delete.c:228-237 - back up the victim (when
                // --backup) before unlinking; a preserved victim is already
                // gone, so the direct unlink is skipped.
                #[cfg(unix)]
                let result = super::backup::remove_file_victim(
                    self.config.flags.backup,
                    self.config.backup_dir.as_deref().map(Path::new),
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
                    self.config.backup_dir.as_deref().map(Path::new),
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
        Ok((stats, 0, removed))
    }

    /// Removes one remembered directory victim, returning what became of
    /// anything found inside it (in upstream's order) and of the directory.
    ///
    /// The collector records a victim's descendants as entries of their own,
    /// so the directory is normally empty by now and one rmdir finishes it.
    /// Anything still inside - a child that appeared since, or the subtree of
    /// a directory that could not be listed when it was remembered - is
    /// walked and removed here, the unlistable directory gets the `opendir`
    /// line and every directory above it the non-empty notice.
    ///
    /// upstream: generator.c:2419 do_delayed_deletions() -> delete.c:109
    /// delete_dir_contents(), flist.c:2384-2385, delete.c:178-180.
    #[allow(clippy::too_many_arguments)]
    fn replay_dir_victim<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        dest_dir: &Path,
        rel: &Path,
        path: &Path,
        metadata_opts: &MetadataOptions,
        writer: &mut W,
    ) -> (Vec<DeletedEntry>, Option<Removal>) {
        let first = remove_single_dir(
            #[cfg(unix)]
            sandbox,
            dest_dir,
            rel,
            path,
        );
        match &first {
            Err(failure) if matches!(classify(failure), DeleteVerdict::NotEmpty) => {}
            _ => return (Vec::new(), Removal::of(first)),
        }
        let mut subtree = Vec::new();
        let mut kept = Vec::new();
        let mut failures = Vec::new();
        let mut filter = DeletionFilter::Flat(&self.deletion_filter_chain);
        let emptied = record_doomed_dir_descendants(
            #[cfg(unix)]
            sandbox,
            dest_dir,
            rel,
            path,
            false,
            &mut filter,
            &mut kept,
            &mut subtree,
            &mut failures,
        );
        for failure in &failures {
            self.report_listing_failure(writer, dest_dir, failure);
        }
        let backup = VictimBackupPolicy {
            enabled: self.config.flags.backup,
            backup_dir: self.config.backup_dir.as_deref().map(Path::new),
            suffix: self.config.effective_backup_suffix(),
            metadata_opts,
            backup_dir_cache: &self.backup_dir_cache,
        };
        remove_recorded_victims(
            #[cfg(unix)]
            sandbox,
            dest_dir,
            &mut subtree,
            &backup,
            false,
        );
        let child_kept = !emptied || subtree.iter().any(|victim| !victim.is_removed());
        subtree.extend(kept.into_iter().map(|dir| DeletedEntry {
            rel: dir,
            is_dir: true,
            is_symlink: false,
            mode: 0,
            removal: Removal::NotEmpty,
        }));
        let top = if child_kept {
            Some(Removal::NotEmpty)
        } else {
            Removal::of(remove_single_dir(
                #[cfg(unix)]
                sandbox,
                dest_dir,
                rel,
                path,
            ))
        };
        (order_deletions_upstream(subtree), top)
    }

    /// Replays the candidates a `--delete-delay` run remembered through the
    /// serial executor, applying the `--max-delete` cap and the
    /// `--one-file-system` boundary as each one is removed.
    ///
    /// The cap continues from the entries the transfer cleared to make room,
    /// and the candidates it refuses join the run-wide `skipped_deletes`.
    ///
    /// Returns `(stats, io_error_bits, victims)`.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:300-313` - `do_delayed_deletions()` calls
    ///   `delete_item(delbuf, mode, flags | DEL_RECURSE)` per remembered name
    /// - `delete.c:217-220` - the cap is tested as each item is removed, so a
    ///   delayed run spends its budget in replay order
    pub(in crate::receiver) fn execute_remembered_deletions<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
    ) -> io::Result<(DeleteStats, i32, Vec<DeletedEntry>)> {
        let remembered = self.delayed_capped_deletions.take();
        let deletion_chain = self.delete_pass_chain();
        let mut state = self.capped_delete_state(
            dest_dir,
            #[cfg(unix)]
            sandbox.map(std::sync::Arc::as_ref),
            #[cfg(unix)]
            self.mount_boundary_dev(dest_dir),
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
            logged,
            ..
        } = state;
        self.add_skipped_deletes(skipped);
        Ok((combined, io_err_bits, logged.unwrap_or_default()))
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
    /// - `generator.c:1786-1792` - `if (statret == 0) delete_item(fname,
    ///   sx.st.st_mode, del_opts)` for a `--delete-missing-args` entry
    /// - `generator.c:1666` - `del_opts = delete_mode || force_delete ?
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
        let deletion_chain = self.delete_pass_chain();
        let recurse = self.del_recurse();
        let mut state = self.capped_delete_state(
            dest_dir,
            #[cfg(unix)]
            sandbox,
            #[cfg(unix)]
            self.mount_boundary_dev(dest_dir),
            self.config.deletion.max_delete.unwrap_or(u64::MAX),
            u64::from(self.effective_del_stats().total()),
            writer,
        );
        for name in names {
            let target = dest_dir.join(name);
            // upstream: generator.c:1782 gen_entry_stat() is an lstat here, so
            // a symlink is removed rather than followed, and generator.c:1789
            // `statret == 0` leaves a missing destination alone.
            let Ok(kind) = std::fs::symlink_metadata(&target).map(|meta| meta.file_type()) else {
                continue;
            };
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
            combined,
            skipped,
            logged,
            ..
        } = state;
        self.add_skipped_deletes(skipped);
        if let Some(logged) = logged {
            self.record_daemon_log_deletions(&logged);
        }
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
    fn delete_pass_chain(&self) -> &filters::FilterChain {
        if self.deletion_filter_chain.is_empty() {
            &self.filter_chain
        } else {
            &self.deletion_filter_chain
        }
    }

    /// The transfer root's device under `--one-file-system`, `None` otherwise.
    ///
    /// upstream: generator.c:351-361 - `filesystem_dev` is the device of the
    /// top directory the delete pass is working under.
    #[cfg(unix)]
    fn mount_boundary_dev(&self, dest_dir: &Path) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        if self.config.flags.one_file_system == 0 {
            return None;
        }
        std::fs::metadata(dest_dir).ok().map(|m| m.dev())
    }

    /// Builds the serial executor's bookkeeping for one sweep or replay.
    fn capped_delete_state<'w, W: crate::writer::MsgInfoSender + ?Sized>(
        &'w self,
        dest_dir: &'w Path,
        #[cfg(unix)] sandbox: Option<&'w fast_io::DirSandbox>,
        #[cfg(unix)] boundary_dev: Option<u64>,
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
            backup_dir: self.config.backup_dir.as_deref().map(PathBuf::from),
            backup_suffix: self.config.effective_backup_suffix().to_owned(),
            metadata_opts: self.build_metadata_options(),
            backup_dir_cache: Arc::clone(&self.backup_dir_cache),
            dry_run: self.config.flags.dry_run,
            logged: self.captures_victim_modes().then(Vec::new),
            receiver: self,
            writer,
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
    /// (`delete.c:217`).
    ///
    /// Returns `(stats, skipped, io_error_bits, ordered_victims)`, where
    /// `skipped` counts the deletions the cap refused (upstream
    /// `skipped_deletes`). Nothing is reported for them here: the caller
    /// settles the run's total once through
    /// [`finish_delete_limit`](Self::finish_delete_limit).
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:delete_in_dir()` - scans one directory, removes unlisted entries
    /// - `generator.c:do_delete_pass()` - full tree walk deletion sweep
    /// - `main.c:1385` - `deletion_count >= max_delete` check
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
        use std::sync::atomic::AtomicU64;

        // upstream: generator.c:330-331 - delete_in_dir() pokes a keepalive
        // (`if (allowed_lull) maybe_send_keepalive(...)`) as it begins scanning a
        // directory, so a remote sender does not time out while the generator is
        // busy sweeping the destination tree without writing to the socket. oc
        // scans directories in parallel workers that cannot reach the writer, so
        // the poke is emitted at the pass boundaries here (entry, and again after
        // the parallel scan) plus per-directory in the serial capped executor.
        // A strict no-op unless --timeout is set (allowed_lull None).
        writer.maybe_send_keepalive_once_written()?;

        let max_delete = self.config.deletion.max_delete;

        // --one-file-system boundary device. When `-x` is active the transfer
        // root's device id pins the filesystem the delete pass may touch: a
        // destination directory whose device differs is a mount point (or a
        // foreign filesystem) that upstream refuses to delete and that pins its
        // parent as non-empty. Captured once here from the top-level
        // destination directory, then compared against each directory entry in
        // the serial executor below.
        //
        // upstream: generator.c:345-356 delete_in_dir() tracks `filesystem_dev`
        // and flist.c:1569-1581 sets FLAG_MOUNT_DIR on a dest dirlist entry
        // whose `st_dev` differs from that boundary; delete_in_dir() then skips
        // it ("cannot delete mount point") and delete.c:89-97
        // delete_dir_contents() pins the parent directory as non-empty.
        #[cfg(unix)]
        let boundary_dev = self.mount_boundary_dev(dest_dir);

        let deletion_chain = self.delete_pass_chain();

        // Whether the deletion chain carries per-directory merge configs
        // (`.rsync-filter`, dir-merge `.filt`/`.filt2`). Computed up front so it
        // can gate both the scan-target expansion below and the per-worker
        // reload further down. When there are no per-dir merge configs the
        // deletion pass behaves exactly as before: dirs_to_scan is keyed off
        // parents-with-a-visible-child and the flat global chain decides.
        let needs_perdir_merge = deletion_chain.has_per_dir_merge();

        let (dir_children, dirs_to_scan) = match scope {
            DeleteScope::WholeList => self.whole_list_scan_set(),
            DeleteScope::Dir { dir, range } => self.segment_scan_set(dir, range.clone()),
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
        // leaf-granular executor that mirrors upstream delete.c:156/181
        // (guard-before-delete, increment-on-success).
        // Route to the serial, leaf-granular executor when either `--max-delete`
        // is set (cap enforcement) or `--one-file-system` is active (mount-point
        // boundary enforcement). Both need the depth-first, per-entry decision
        // the parallel wholesale-remove fast path cannot express: the cap must
        // count individual leaves, and the mount check must preserve a foreign
        // filesystem nested anywhere inside a doomed subtree while pinning its
        // parent. When neither is set the parallel fast path runs unchanged, so
        // the common (no `-x`, no cap) delete pass pays zero extra cost.
        #[cfg(unix)]
        let use_serial_executor = max_delete.is_some() || boundary_dev.is_some();
        #[cfg(not(unix))]
        let use_serial_executor = max_delete.is_some();
        if use_serial_executor {
            // A one-file-system run without `--max-delete` has no cap, so an
            // unreachable u64::MAX sentinel keeps the executor's guard-before-
            // delete logic intact without ever tripping the limit warning.
            let limit = max_delete.unwrap_or(u64::MAX);
            return self.delete_extraneous_files_capped(
                dest_dir,
                &dir_children,
                &dirs_to_scan,
                deletion_chain,
                needs_perdir_merge,
                #[cfg(unix)]
                sandbox,
                writer,
                limit,
                budget_used,
                #[cfg(unix)]
                boundary_dev,
                collect_only,
            );
        }

        // Directories are swept in windows of `window` in visit order: list a
        // window in parallel, stop at its first directory whose listing failed,
        // delete the rest in parallel, then drop the listings. Only one window's
        // listings are held at a time, and a directory after a failed listing is
        // never touched.
        //
        // upstream: generator.c:339-346 - delete_in_dir() refuses to start
        // another directory's sweep once io_error holds IOERR_GENERAL (set by a
        // failed opendir, flist.c:2384) unless --ignore-errors, printing the
        // notice once; the sweep that met the failure finishes its own list.
        let window = self
            .parallel_thresholds
            .for_op(crate::parallel_io::ParallelOp::Deletion);
        let sweep = Arc::new(ParallelSweep {
            dest_dir: dest_dir.to_path_buf(),
            dir_children,
            chain: {
                // upstream: exclude.c:push_local_filters() via
                // change_local_filter_dir() - leading-`/` rules in a directory's
                // merge file re-anchor at the transfer root.
                let mut chain = deletion_chain.clone();
                chain.set_transfer_root(dest_dir.to_path_buf());
                chain
            },
            needs_perdir_merge,
            #[cfg(unix)]
            sandbox: sandbox.cloned(),
            max_delete,
            deletions_performed: AtomicU64::new(0),
            capture_mode: self.captures_victim_modes(),
            collect_only,
            dry_run: self.config.flags.dry_run,
            backup_enabled: self.config.flags.backup,
            backup_dir: self.config.backup_dir.as_deref().map(PathBuf::from),
            backup_suffix: self.config.effective_backup_suffix().to_owned(),
            metadata_opts: self.build_metadata_options(),
            backup_dir_cache: Arc::clone(&self.backup_dir_cache),
        });

        let mut combined = DeleteStats::new();
        let mut io_err_bits: i32 = 0;
        let mut all_deleted: Vec<DeletedEntry> = Vec::new();
        // A run with fewer directories than one window stays serial, as the
        // single parallel pass before the windows did.
        let min_parallel = if dirs_to_scan.len() >= window {
            1
        } else {
            usize::MAX
        };
        // upstream: generator.c:364-368 - a victim backed up into a
        // --backup-dir lands where a later victim's removal must find it, so
        // those removals run one at a time in visit order.
        let serial_apply = sweep.backup_dir.is_some();
        let mut pending = dirs_to_scan.into_iter();
        let mut skip_notice = false;
        loop {
            let batch: Vec<PathBuf> = pending.by_ref().take(window.max(1)).collect();
            if batch.is_empty() {
                break;
            }
            let scanner = Arc::clone(&sweep);
            let mut scans =
                crate::parallel_io::map_blocking(batch, min_parallel, move |dir| scanner.scan(dir));
            if scans.iter().any(DirScan::stops_deletion) {
                // upstream: cleanup.c:218 - the run exits 23 either way.
                io_err_bits |= crate::generator::io_error_flags::IOERR_GENERAL;
            }
            let stop = if self.config.deletion.ignore_errors {
                None
            } else {
                scans.iter().position(DirScan::stops_deletion)
            };
            let mut withheld =
                stop.is_some_and(|index| index + 1 < scans.len()) || pending.len() > 0;
            if let Some(index) = stop {
                scans.truncate(index + 1);
            }
            for failure in scans.iter().flat_map(|scan| &scan.listing_failures) {
                self.report_listing_failure(writer, dest_dir, failure);
            }
            let mut late_stop = false;
            let applied = if serial_apply {
                let mut applied = Vec::with_capacity(scans.len());
                let mut rest = scans.into_iter();
                for scan in rest.by_ref() {
                    let (stats, deleted_paths, late) = sweep.apply(scan);
                    applied.push((stats, deleted_paths));
                    if late.is_empty() {
                        continue;
                    }
                    for failure in &late {
                        self.report_listing_failure(writer, dest_dir, failure);
                    }
                    io_err_bits |= crate::generator::io_error_flags::IOERR_GENERAL;
                    if !self.config.deletion.ignore_errors {
                        late_stop = true;
                        withheld = rest.len() > 0 || pending.len() > 0;
                        break;
                    }
                }
                applied
            } else {
                let applier = Arc::clone(&sweep);
                crate::parallel_io::map_blocking(scans, min_parallel, move |scan| {
                    let (stats, deleted_paths, _) = applier.apply(scan);
                    (stats, deleted_paths)
                })
            };
            // upstream: generator.c:330-331 - the workers above had no writer
            // access, so poke the keepalive at the edge of each silent window.
            // A strict no-op unless --timeout is set.
            writer.maybe_send_keepalive_once_written()?;
            for (stats, deleted_paths) in applied {
                combined.files = combined.files.saturating_add(stats.files);
                combined.dirs = combined.dirs.saturating_add(stats.dirs);
                combined.symlinks = combined.symlinks.saturating_add(stats.symlinks);
                combined.devices = combined.devices.saturating_add(stats.devices);
                combined.specials = combined.specials.saturating_add(stats.specials);
                all_deleted.extend(deleted_paths);
            }
            if stop.is_some() || late_stop {
                skip_notice = withheld;
                break;
            }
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
        // do_delayed_deletions() (generator.c:2419), not at remember_delete()
        // time. The ordered victim list is returned for that later execution.
        if !collect_only {
            let emit_itemize = self.should_emit_itemize();
            let server_mode = !self.config.connection.client_mode;
            let protocol = self.protocol.as_u8();
            let suppress_msg_deleted = self.config.deletion.suppress_msg_deleted;
            let mut msg_budget = MsgDeletedBudget::new();
            for entry in &all_deleted {
                match &entry.removal {
                    // upstream: log.c:930 log_delete() - a server generator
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
        } else {
            // A directory a protected child keeps is reported when the
            // decision is made; only removable victims are deferred.
            for entry in all_deleted.iter().filter(|entry| !entry.is_removed()) {
                self.report_removal(writer, &entry.rel, &entry.removal);
            }
        }
        if skip_notice {
            // upstream: generator.c:339-346 - the delete_in_dir() after the
            // failed one prints the notice and returns; so does every later
            // one, after the lines the earlier sweeps printed.
            self.emit_io_error_skip_notice(writer);
        }
        let all_deleted = all_deleted
            .into_iter()
            .filter(DeletedEntry::is_removed)
            .collect();

        // Only the serial executor above enforces a cap, so nothing is skipped
        // on this path.
        Ok((combined, 0, io_err_bits, all_deleted))
    }

    /// Devices of the transfer's top directories in the destination, the
    /// filesystems `--one-file-system` lets the delete pass scan.
    ///
    /// upstream: generator.c:351-361 delete_in_dir() records each
    /// FLAG_TOP_DIR directory's device in `dev_tbl` and skips any other
    /// directory whose device is not in it. `root_dev` is the destination
    /// root's device, which the transfer root always lives on.
    #[cfg(unix)]
    fn top_dir_devices(&self, dest_dir: &Path, root_dev: u64) -> std::collections::HashSet<u64> {
        use std::os::unix::fs::MetadataExt;
        let mut devs = std::collections::HashSet::from([root_dev]);
        for (_, entry) in self.dir_entries_indexed() {
            if entry.top_dir()
                && let Ok(meta) = std::fs::symlink_metadata(dest_dir.join(entry.path()))
            {
                devs.insert(meta.dev());
            }
        }
        devs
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
        // (flist.c:2659 send_file_name(".", ... & ~FLAG_CONTENT_DIR), decoded as
        // content_dir() == false). Likewise every implied parent dir created
        // under --files-from / --relative clears FLAG_CONTENT_DIR
        // (flist.c:2174). Only content dirs are scan targets; scanning an
        // implied dir would delete a stale destination file inside it that
        // upstream preserves (DATA-LOSS).
        //
        // `content_dirs` records exactly which file-list directories carry the
        // flag, so `dirs_to_scan` can be filtered to them below. The keep-set
        // map (`dir_children`) is still built for every parent - it only decides
        // which children survive a scan, not whether the parent is scanned.
        let mut root_is_content_dir = false;
        let mut content_dirs: HashSet<PathBuf> = HashSet::new();

        for entry in &self.file_list {
            let relative = entry.path();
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
                dir_children.entry(relative.to_path_buf()).or_default();
                content_dirs.insert(relative.to_path_buf());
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
        // FLAG_CONTENT_DIR, matching the generator.c:376/1534/2317 gate.
        let mut dirs_to_scan: Vec<PathBuf> = dir_children
            .keys()
            .filter(|dir| content_dirs.contains(*dir))
            .cloned()
            .collect();
        dirs_to_scan.sort_unstable();
        (dir_children, dirs_to_scan)
    }

    /// Scan set of one INC_RECURSE sub-list: the single directory `dir`, keyed
    /// to the names `file_list[range]` lists under it.
    ///
    /// The caller has already applied upstream's `FLAG_CONTENT_DIR` gate to
    /// `dir` (generator.c:2792), so it is scanned unconditionally. Only
    /// entries whose parent is `dir` join the keep-set because upstream's
    /// probe compares full names (generator.c:347 `flist_find_ignore_dirness`
    /// -> `f_name_cmp`), so a same-named entry of another directory never
    /// protects a victim here.
    fn segment_scan_set(&self, dir: &Path, range: std::ops::Range<usize>) -> ScanSet {
        let keep = self.file_list[range]
            .iter()
            .map(FileEntry::path)
            .filter(|relative| relative.as_os_str() != "." && parent_dir(relative) == dir)
            .filter_map(|relative| relative.file_name())
            .map(normalize_filename_for_compare)
            .collect();
        let dir = dir.to_path_buf();
        (std::iter::once((dir.clone(), keep)).collect(), vec![dir])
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
    /// (`delete.c:156` guard, `delete.c:181` increment). Directory processing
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
        dirs_to_scan: &[PathBuf],
        deletion_chain: &filters::FilterChain,
        needs_perdir_merge: bool,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
        limit: u64,
        budget_used: u64,
        #[cfg(unix)] boundary_dev: Option<u64>,
        remember: bool,
    ) -> io::Result<(DeleteStats, u64, i32, Vec<DeletedEntry>)> {
        let mut state = self.capped_delete_state(
            dest_dir,
            #[cfg(unix)]
            sandbox.map(std::sync::Arc::as_ref),
            #[cfg(unix)]
            boundary_dev,
            limit,
            budget_used,
            writer,
        );

        #[cfg(unix)]
        let top_devs = boundary_dev.map(|root| self.top_dir_devices(dest_dir, root));

        for dir_relative in dirs_to_scan {
            // upstream: generator.c:330-331 - poke a keepalive at the start of
            // each per-directory scan, matching delete_in_dir()'s cadence
            // exactly on this serial path. A strict no-op unless --timeout is set.
            state.writer.maybe_send_keepalive_once_written()?;
            // Stop scanning once the cap is exhausted: every further candidate
            // would only add to the skipped count, and upstream stops issuing
            // deletions the moment the limit is reached.
            let dest_path = if dir_relative.as_os_str() == "." {
                dest_dir.to_path_buf()
            } else {
                dest_dir.join(dir_relative)
            };
            // upstream: generator.c:351-361 delete_in_dir() - under `-x` a
            // directory on a filesystem no top directory lives on is not
            // scanned at all, so nothing inside a foreign mount is deleted.
            #[cfg(unix)]
            if top_devs
                .as_ref()
                .is_some_and(|devs| outside_filesystems(&dest_path, devs))
            {
                continue;
            }
            let Some(keep) = dir_children.get(dir_relative) else {
                continue;
            };

            // Reload this destination directory's per-directory merge rules so
            // dir-merge self-exclusion and merge-driven excludes stay active,
            // mirroring the parallel worker.
            let mut local_chain = if needs_perdir_merge {
                let mut chain = deletion_chain.clone();
                chain.set_transfer_root(dest_dir.to_path_buf());
                chain.reload_for_directory(dest_dir, dir_relative);
                Some(chain)
            } else {
                None
            };

            let scan_rel: &Path = if dir_relative.as_os_str() == "." {
                Path::new("")
            } else {
                dir_relative.as_path()
            };
            let entries = match state.scan_dir(scan_rel, &dest_path) {
                Ok(entries) => entries,
                // upstream: flist.c:2378-2382 - a vanished directory is skipped
                // silently.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) if is_fail_loud(e.kind()) => return Err(e),
                Err(e) => {
                    // upstream: generator.c:364 - the sweep's own get_dirlist()
                    // fails, so it deletes nothing and no later sweep starts.
                    state.report_unlisted(&dest_path, e);
                    break;
                }
            };

            // Collect the extraneous candidates that survive the keep-set and
            // filter rules, then visit them in upstream reverse-sorted order.
            let mut candidates: Vec<CappedCandidate> = Vec::new();
            for (name, is_dir, is_symlink) in entries {
                let normalized = normalize_filename_for_compare(&name);
                if keep.contains(&normalized) {
                    continue;
                }
                let rel_for_filter = if dir_relative.as_os_str() == "." {
                    PathBuf::from(&name)
                } else {
                    dir_relative.join(&name)
                };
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
                // upstream: generator.c:372-377 delete_in_dir() - a mount point
                // is passed over before the remember-or-delete choice, so a
                // delayed run reports it during the walk.
                if state.is_mount_point(&path, candidate.is_dir, candidate.is_symlink) {
                    info_log!(
                        Mount,
                        1,
                        "cannot delete mount point: {}",
                        candidate.rel.display()
                    );
                    continue;
                }
                // upstream: generator.c:386-390 - `delete_during == 2` hands the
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
            // upstream: generator.c:339-346 - the sweep that met a listing
            // failure finished its own list; no later directory is swept.
            if state.stopped() {
                break;
            }
        }

        let CappedDeleteState {
            combined,
            skipped,
            io_err_bits,
            logged,
            ..
        } = state;
        Ok((combined, skipped, io_err_bits, logged.unwrap_or_default()))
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
    /// - `delete.c:241-256` - the single `stats.deleted_*` bump both paths reach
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
    /// (`delete.c:126-127`), so each child is itemized (`deleting NAME`),
    /// counted into the delete stats, backed up under `--backup`, and capped by
    /// `--max-delete` exactly like a delete-pass victim - while the directory
    /// node itself stays silent and uncounted because the caller's `rmdir` keeps
    /// `DEL_MAKE_ROOM` set (`delete.c:241`).
    ///
    /// The `--max-delete` counter continues upstream's global
    /// `stats.deleted_files`, and each child the cap refuses joins the run-wide
    /// `skipped_deletes`. One deliberate narrowing against
    /// `delete_dir_contents()`: a failed scan raises no `io_error` bit of its
    /// own - the caller's `rmdir` then fails `ENOTEMPTY` and reports the refusal
    /// at `FERROR_XFER`, which is what lifts the exit code.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:1629` / `generator.c:2481` - `delete_mode || force_delete ? DEL_RECURSE : 0`
    /// - `delete.c:205-211` - `delete_item()` calls `delete_dir_contents()` first
    /// - `delete.c:126-127` - `DEL_MAKE_ROOM` stripped for the recursion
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
        // upstream: generator.c:345-356 - the `-x` boundary is the transfer
        // root's device; a child on another device is a mount point that pins
        // its parent non-empty.
        #[cfg(unix)]
        let boundary_dev: Option<u64> = if self.config.flags.one_file_system >= 1 {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(dest_dir).ok().map(|m| m.dev())
        } else {
            None
        };

        let mut state = CappedDeleteState {
            dest_dir,
            #[cfg(unix)]
            sandbox,
            #[cfg(unix)]
            boundary_dev,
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
            backup_dir: self.config.backup_dir.as_deref().map(PathBuf::from),
            backup_suffix: self.config.effective_backup_suffix().to_owned(),
            metadata_opts: self.build_metadata_options(),
            backup_dir_cache: Arc::clone(&self.backup_dir_cache),
            dry_run: self.config.flags.dry_run,
            logged: self.captures_victim_modes().then(Vec::new),
            receiver: self,
            writer,
        };
        let emptied = state.remove_dir_contents(
            relative,
            path,
            &mut DeletionFilter::Flat(&self.deletion_filter_chain),
        )?;
        // upstream: delete.c:217-218 - a capped child bumps the same
        // `skipped_deletes` the delete sweeps do.
        self.add_skipped_deletes(state.skipped);
        if let Some(logged) = state.logged.take() {
            self.record_daemon_log_make_room_deletions(&logged);
        }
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
/// upstream: generator.c:197-218 `remember_delete()` records each candidate's
/// mode and name; generator.c:300-313 `do_delayed_deletions()` replays them.
#[derive(Debug)]
pub(in crate::receiver) struct RememberedDir {
    dir: PathBuf,
    chain: Option<filters::FilterChain>,
    candidates: Vec<CappedCandidate>,
}

/// Mutable bookkeeping threaded through the recursive capped deletion walk.
struct CappedDeleteState<'w, W: ?Sized> {
    /// Deletion root. Anchors the Unix sandbox-anchored scan path and the
    /// per-victim backup-path computation on every platform.
    dest_dir: &'w Path,
    #[cfg(unix)]
    sandbox: Option<&'w fast_io::DirSandbox>,
    /// `--one-file-system` boundary device (the transfer root's `st_dev`).
    /// `Some` only when `-x` is active; a directory entry whose device differs
    /// is a mount point that must be preserved and pins its parent as
    /// non-empty. See [`crosses_mount_boundary`].
    #[cfg(unix)]
    boundary_dev: Option<u64>,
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
    /// `--backup-dir` chain validated by the session's previous backup.
    backup_dir_cache: Arc<engine::BackupDirCache>,
    /// `--dry-run`: report and count each victim without removing it.
    dry_run: bool,
    /// Entries removed so far, recorded only when a daemon log will render
    /// them (see [`ReceiverContext::captures_victim_modes`]).
    logged: Option<Vec<DeletedEntry>>,
    /// Routes the pass's notices the way every other receiver notice goes.
    receiver: &'w ReceiverContext,
    writer: &'w mut W,
}

impl<W: crate::writer::MsgInfoSender + ?Sized> CappedDeleteState<'_, W> {
    /// Reports a directory the pass could not list and sets IOERR_GENERAL,
    /// which stops every later sweep.
    ///
    /// upstream: flist.c:2384-2385 with generator.c:339-346.
    fn report_unlisted(&mut self, path: &Path, error: io::Error) {
        let failure = ListingFailure {
            path: path.to_path_buf(),
            error,
        };
        self.receiver
            .report_listing_failure(self.writer, self.dest_dir, &failure);
        self.io_err_bits |= crate::generator::io_error_flags::IOERR_GENERAL;
    }

    /// Whether a listing failure has stopped the pass.
    const fn stopped(&self) -> bool {
        self.io_err_bits & crate::generator::io_error_flags::IOERR_GENERAL != 0
    }

    /// Lists the immediate children of `target_path` as
    /// `(name, is_dir, is_symlink)`, routing through the sandbox helper on
    /// Unix so the listing is anchored the same way as the parallel worker.
    fn scan_dir(
        &self,
        relative: &Path,
        target_path: &Path,
    ) -> io::Result<Vec<(std::ffi::OsString, bool, bool)>> {
        #[cfg(unix)]
        {
            let mut out = Vec::new();
            let iter = fast_io::read_dir_via_sandbox_or_fallback(
                self.sandbox,
                self.dest_dir,
                relative,
                target_path,
            )?;
            for entry in iter {
                let view = match entry {
                    Ok(view) => view,
                    Err(_) => continue,
                };
                let kind = view.file_type();
                out.push((
                    view.file_name().to_os_string(),
                    kind.is_some_and(fast_io::EntryKind::is_dir),
                    kind.is_some_and(fast_io::EntryKind::is_symlink),
                ));
            }
            Ok(out)
        }
        #[cfg(not(unix))]
        {
            let _ = relative;
            let mut out = Vec::new();
            for entry in std::fs::read_dir(target_path)? {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                let ft = entry.file_type().ok();
                out.push((
                    entry.file_name(),
                    ft.as_ref().is_some_and(std::fs::FileType::is_dir),
                    ft.as_ref().is_some_and(std::fs::FileType::is_symlink),
                ));
            }
            Ok(out)
        }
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
    /// - `delete.c:91-181` - `delete_dir_contents()`
    fn remove_dir_contents(
        &mut self,
        rel: &Path,
        path: &Path,
        filter: &mut DeletionFilter<'_>,
    ) -> io::Result<bool> {
        let mut children = match self.scan_dir(rel, path) {
            Ok(children) => children,
            // upstream: flist.c:2378-2382 - a vanished directory lists as
            // empty, silently.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) if is_fail_loud(e.kind()) => return Err(e),
            Err(e) => {
                // upstream: delete.c:109 with flist.c:2384-2385 - the
                // directory lists as empty, the opendir line is printed and
                // IOERR_GENERAL stops the later sweeps; its rmdir then meets
                // ENOTEMPTY.
                self.report_unlisted(path, e);
                return Ok(false);
            }
        };
        sort_reverse_dirlist_by(&mut children, |child| (Path::new(&child.0), child.1));

        let guard = filter.enter(path);
        let mut all_removed = true;
        for (child_name, child_is_dir, child_is_symlink) in children {
            let child_rel = rel.join(&child_name);
            let child_path = path.join(&child_name);
            // upstream: delete.c:108-110 - get_dirlist() leaves out a child the
            // filters protect, which keeps the directory.
            if !filter.allows(&child_rel, child_is_dir) {
                all_removed = false;
                continue;
            }
            // upstream: delete.c:144-152 - a mount point is left alone and
            // keeps every directory above it.
            if self.is_mount_point(&child_path, child_is_dir, child_is_symlink) {
                debug_log!(
                    Del,
                    1,
                    "mount point, {}, pins parent directory",
                    child_rel.display()
                );
                all_removed = false;
                continue;
            }
            // upstream: delete.c:158-161 - a subdirectory is emptied first.
            let emptied = !child_is_dir
                || child_is_symlink
                || self.remove_dir_contents(&child_rel, &child_path, filter)?;
            if !emptied {
                self.report_non_empty_dir(&child_rel);
                all_removed = false;
            }
            if !self.delete_child(
                &child_rel,
                &child_path,
                child_is_dir,
                child_is_symlink,
                emptied,
            )? {
                all_removed = false;
            }
        }
        filter.leave(guard);
        Ok(all_removed)
    }

    /// Removes one child of a directory being emptied. Returns `true` when the
    /// child is gone.
    ///
    /// Upstream removes the child whatever the recursion into it returned: the
    /// `DEL_DIR_IS_EMPTY` flag skips `delete_item()`'s own content check, so a
    /// subdirectory that kept an entry is still counted against the cap, and
    /// below the cap its `rmdir` fails `ENOTEMPTY` and names it a second time.
    /// That `rmdir` is not issued here: its outcome is known. Under
    /// `--dry-run` upstream's `do_rmdir()` reports success without looking, so
    /// the subdirectory is logged as deleted.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:126-127`, `delete.c:162-163` - `delete_item()` with
    ///   `DEL_DIR_IS_EMPTY` after `delete_dir_contents()`
    /// - `delete.c:259-263` - the `ENOTEMPTY` report
    /// - `syscall.c:1598-1600` - `do_rmdir()` under `dry_run`
    fn delete_child(
        &mut self,
        rel: &Path,
        path: &Path,
        is_dir: bool,
        is_symlink: bool,
        emptied: bool,
    ) -> io::Result<bool> {
        if emptied || self.dry_run || self.deleted >= self.limit {
            return self.delete_emptied(rel, path, is_dir, is_symlink);
        }
        self.report_non_empty_dir(rel);
        Ok(false)
    }

    /// Removes one entry, dealing with a directory's contents first. Returns
    /// `true` when the entry was removed and `false` when it (or part of its
    /// subtree) was left in place.
    ///
    /// `recurse` is upstream's `DEL_RECURSE`: with it a directory is emptied,
    /// without it one that lists anything is kept. Either way a directory left
    /// non-empty is named, and is neither removed nor counted against the cap.
    ///
    /// upstream: delete.c:193-215 - `delete_item()` without
    /// `DEL_DIR_IS_EMPTY`; delete.c:113-118 - `delete_dir_contents()` only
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
        self.delete_emptied(rel, path, is_dir, is_symlink)
    }

    /// True when the directory at `path` lists at least one entry. A directory
    /// that cannot be read counts as empty: the `rmdir` that follows reports it.
    fn dir_has_entries(&self, rel: &Path, path: &Path) -> bool {
        #[cfg(unix)]
        {
            fast_io::read_dir_via_sandbox_or_fallback(self.sandbox, self.dest_dir, rel, path)
                .is_ok_and(|mut entries| entries.next().is_some())
        }
        #[cfg(not(unix))]
        {
            let _ = rel;
            std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some())
        }
    }

    /// Removes a non-directory or an emptied directory under the cap.
    ///
    /// upstream: delete.c:217-220 - guard before delete, `skipped_deletes++`
    /// once the limit is reached.
    fn delete_emptied(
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

    /// True when `path` is a directory on another filesystem than the transfer
    /// root while `--one-file-system` is active.
    ///
    /// upstream: flist.c:1719-1729 sets `FLAG_MOUNT_DIR` on such a dirlist
    /// entry; the delete pass never removes it.
    fn is_mount_point(&self, path: &Path, is_dir: bool, is_symlink: bool) -> bool {
        #[cfg(unix)]
        if is_dir
            && !is_symlink
            && let Some(boundary) = self.boundary_dev
        {
            use std::os::unix::fs::MetadataExt;
            return std::fs::symlink_metadata(path)
                .is_ok_and(|meta| crosses_mount_boundary(boundary, meta.dev()));
        }
        #[cfg(not(unix))]
        let _ = (path, is_dir, is_symlink);
        false
    }

    /// Names a directory the pass could not empty, relative to the destination
    /// as upstream's generator knows it.
    ///
    /// upstream: delete.c:176-179 and delete.c:260-262 - an unconditional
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
        let mode = self.logged.is_some().then(|| {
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
                if let (Some(logged), Some(mode)) = (self.logged.as_mut(), mode) {
                    logged.push(DeletedEntry {
                        rel: rel.to_path_buf(),
                        is_dir,
                        is_symlink,
                        mode,
                        removal: Removal::Removed,
                    });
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
            // upstream: delete.c:260-269 - ENOENT counts as removed; any other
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
    /// delete.c:228-237); directories are never backed up here.
    fn raw_unlink(&self, rel: &Path, path: &Path, is_dir: bool) -> Result<(), DeleteFailure> {
        // upstream: syscall.c:848-850 do_unlink() and syscall.c:1598-1600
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

/// What the parallel delete pass shares with its workers.
///
/// Workers cannot reach `self`, so the settings they consult are carried as
/// owned values.
struct ParallelSweep {
    dest_dir: PathBuf,
    dir_children: std::collections::HashMap<PathBuf, std::collections::HashSet<std::ffi::OsString>>,
    /// The deletion chain, re-anchored at the transfer root. Cloned per
    /// directory when it carries per-directory merge configs.
    chain: filters::FilterChain,
    needs_perdir_merge: bool,
    #[cfg(unix)]
    sandbox: Option<Arc<fast_io::DirSandbox>>,
    max_delete: Option<u64>,
    /// upstream: main.c:1389 - deletion_count >= max_delete
    deletions_performed: std::sync::atomic::AtomicU64,
    /// Only a daemon log renders a victim's full mode (`%B`).
    capture_mode: bool,
    collect_only: bool,
    /// upstream: syscall.c:848-850 / :1529-1531 - under dry_run the unlink
    /// and rmdir are no-ops, but the victim is still logged and counted.
    dry_run: bool,
    /// upstream: delete.c:165-174 - each file victim is backed up (when
    /// --backup) before it is unlinked.
    backup_enabled: bool,
    backup_dir: Option<PathBuf>,
    backup_suffix: String,
    /// upstream: backup.c:copy_valid_path - the --backup-dir parent tree
    /// inherits attrs from the source dir.
    metadata_opts: MetadataOptions,
    backup_dir_cache: Arc<engine::BackupDirCache>,
}

/// One extraneous entry the scan decided to delete.
///
/// A window of scans is held until it is applied, so a victim keeps only its
/// leaf name; its paths are rebuilt from the scan's directory when it is
/// removed. What only a real directory needs is boxed.
struct PlannedVictim {
    name: std::ffi::OsString,
    is_dir: bool,
    is_symlink: bool,
    mode: u32,
    doomed: Option<Box<DoomedDir>>,
}

/// The walk of a doomed directory, as the scan recorded it.
struct DoomedDir {
    /// Descendants of the doomed directory, each its own deletion.
    subtree: Vec<DeletedEntry>,
    /// Directories a protected or unlistable descendant keeps.
    kept: Vec<PathBuf>,
    /// Whether the subtree may be removed wholesale.
    emptied: bool,
}

impl DoomedDir {
    /// A victim with nothing below it: removed on its own.
    fn leaf() -> Self {
        Self {
            subtree: Vec::new(),
            kept: Vec::new(),
            emptied: true,
        }
    }
}

/// One directory's sweep as the scan decided it, before anything is removed.
#[derive(Default)]
struct DirScan {
    /// The directory, relative to the destination, as the walk names it.
    dir_relative: PathBuf,
    /// The directory's path, the victims' parent.
    dest_path: PathBuf,
    victims: Vec<PlannedVictim>,
    /// Directories that could not be listed, in the order they were met.
    listing_failures: Vec<ListingFailure>,
    /// The directory's merge-reloaded chain, kept under --backup-dir for the
    /// apply step's second walk of each directory victim.
    chain: Option<filters::FilterChain>,
    /// A listing refused for a reason that is not a plain permission or
    /// lookup failure: an `ELOOP` from a swapped symlink, a sandbox refusal,
    /// or `ENOTDIR` from a planted file.
    refused: bool,
}

impl DirScan {
    /// A scan of a directory whose own listing failed: nothing in it is a
    /// victim.
    ///
    /// upstream: flist.c:2378-2385 - `ENOENT` is skipped silently; any other
    /// errno sets IOERR_GENERAL. The permission class and `ENOTDIR` are
    /// reported with the `opendir` line: a delete sweep lists through
    /// get_dirlist(..., 0) (generator.c:364, delete.c:109), so the
    /// FLAG_PERHAPS_DIR exemption at flist.c:2382 never applies. The other
    /// sandbox refusal classes keep their silent IOERR_GENERAL (see
    /// [`is_fail_loud`]).
    fn unlisted(path: &Path, error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            Self::default()
        } else if error.raw_os_error() != Some(fast_io::errno::ENOTDIR)
            && is_fail_loud(error.kind())
        {
            Self {
                refused: true,
                ..Self::default()
            }
        } else {
            Self {
                listing_failures: vec![ListingFailure {
                    path: path.to_path_buf(),
                    error,
                }],
                ..Self::default()
            }
        }
    }

    /// Whether this sweep set IOERR_GENERAL, so no later directory is swept.
    fn stops_deletion(&self) -> bool {
        self.refused || !self.listing_failures.is_empty()
    }
}

impl ParallelSweep {
    /// Lists `dir_relative` and decides its victims, removing nothing.
    ///
    /// upstream: generator.c:delete_in_dir() - get_dirlist() of the directory,
    /// then, for every entry the file list lacks and the filters allow, the
    /// read-only part of delete_item()/delete_dir_contents().
    fn scan(&self, dir_relative: PathBuf) -> DirScan {
        use std::sync::atomic::Ordering;

        let dest_path = if dir_relative.as_os_str() == "." {
            self.dest_dir.clone()
        } else {
            self.dest_dir.join(&dir_relative)
        };
        let Some(keep) = self.dir_children.get(&dir_relative) else {
            return DirScan::default();
        };

        #[cfg(unix)]
        let sandbox_ref = self.sandbox.as_deref();
        #[cfg(unix)]
        let read_dir_iter = {
            // SEC-1.q2 audit row #5: anchor the directory listing on the
            // sandbox dirfd when the scan target is the root or a
            // single-component subdir; the helper falls back to
            // `std::fs::read_dir` for multi-component descents and the
            // sandbox-off case.
            let scan_rel: &Path = if dir_relative.as_os_str() == "." {
                Path::new("")
            } else {
                dir_relative.as_path()
            };
            match fast_io::read_dir_via_sandbox_or_fallback(
                sandbox_ref,
                &self.dest_dir,
                scan_rel,
                &dest_path,
            ) {
                Ok(iter) => iter,
                Err(e) => return DirScan::unlisted(&dest_path, e),
            }
        };
        #[cfg(not(unix))]
        let read_dir_iter = match std::fs::read_dir(&dest_path) {
            Ok(iter) => iter,
            Err(e) => return DirScan::unlisted(&dest_path, e),
        };

        // upstream parity: reload this destination directory's per-directory
        // merge rules (and its inheriting ancestors') so dir-merge
        // self-exclusion and merge-driven excludes are active while deciding
        // deletions. `reload_for_directory` takes `&mut self`, so each worker
        // reloads onto its own clone of the chain.
        let mut local_chain = if self.needs_perdir_merge {
            let mut chain = self.chain.clone();
            chain.reload_for_directory(&self.dest_dir, &dir_relative);
            Some(chain)
        } else {
            None
        };

        // upstream: generator.c:delete_in_dir() emits this at
        // `DEBUG_GTE(DEL, 2)` for every destination directory whose contents
        // are scanned for deletion.
        debug_log!(Del, 2, "delete_in_dir({})", dest_path.display());

        #[cfg(unix)]
        let mut listed: Vec<(std::ffi::OsString, bool, bool)> = read_dir_iter
            .filter_map(Result::ok)
            .map(|view| {
                let kind = view.file_type();
                (
                    view.file_name().to_os_string(),
                    kind.is_some_and(fast_io::EntryKind::is_dir),
                    kind.is_some_and(fast_io::EntryKind::is_symlink),
                )
            })
            .collect();
        #[cfg(not(unix))]
        let mut listed: Vec<(std::ffi::OsString, bool, bool)> = read_dir_iter
            .filter_map(Result::ok)
            .map(|entry| {
                let file_type = entry.file_type().ok();
                (
                    entry.file_name(),
                    file_type.as_ref().is_some_and(|ft| ft.is_dir()),
                    file_type.as_ref().is_some_and(|ft| ft.is_symlink()),
                )
            })
            .collect();
        // upstream: generator.c:364-368 - the dirlist is sorted and walked from
        // the end. The visit order is observable: a removal can change what a
        // later one finds, as when a victim is backed up into a --backup-dir
        // that is itself further down the list.
        sort_reverse_dirlist_by(&mut listed, |entry| (Path::new(&entry.0), entry.1));

        let mut scan = DirScan {
            victims: Vec::with_capacity(listed.len()),
            ..DirScan::default()
        };
        // One buffer each for the victim's relative and full path, reused
        // across the listing: the scan allocates no path per entry.
        let mut rel = if dir_relative.as_os_str() == "." {
            PathBuf::new()
        } else {
            dir_relative.clone()
        };
        let mut path = dest_path.clone();
        let mut leaf_pushed = false;
        for (name, is_dir, is_symlink) in listed {
            if keep.contains(&normalize_filename_for_compare(&name)) {
                continue;
            }
            if leaf_pushed {
                rel.pop();
                path.pop();
            }
            rel.push(&name);
            path.push(&name);
            leaf_pushed = true;

            // upstream: generator.c:delete_in_dir() - is_excluded() check
            // before deletion. allows_deletion() evaluates protect/risk rules.
            //
            // Strip the implicit "." directory prefix when scanning the
            // deletion root so a glob like `?` does not see the dot as a
            // single-character directory component. Top-level entries are bare
            // names ("delete.txt"), not "./delete.txt" (upstream log_delete,
            // delete.c:180).
            let allows = match &local_chain {
                Some(chain) => chain.allows_deletion(&rel, is_dir),
                None => self.chain.allows_deletion(&rel, is_dir),
            };
            if !allows {
                // upstream: generator.c:delete_in_dir() - an excluded entry
                // never enters get_dirlist()'s candidate set, so it is
                // silently protected from deletion.
                debug_log!(
                    Del,
                    3,
                    "not deleting {} (protected by filter rule)",
                    rel.display()
                );
                continue;
            }

            if let Some(limit) = self.max_delete {
                if self.deletions_performed.load(Ordering::Relaxed) >= limit {
                    break;
                }
                self.deletions_performed.fetch_add(1, Ordering::Relaxed);
            }

            // upstream: delete.c:80-109 delete_dir_contents() logs (via
            // delete_item()->log_delete()) every descendant of a doomed
            // directory, children first, before the directory's own line. The
            // apply step may remove the subtree wholesale, so enumerate the
            // descendants here (read-only) and record each as its own deletion;
            // order_deletions_upstream re-derives the emission order. Only a
            // real directory is walked - a symlink (even to a directory) is a
            // leaf.
            let mut subtree: Vec<DeletedEntry> = Vec::new();
            let mut kept: Vec<PathBuf> = Vec::new();
            let mut failures: Vec<ListingFailure> = Vec::new();
            let mut filter = match local_chain.as_mut() {
                Some(chain) => DeletionFilter::PerDir(chain),
                None => DeletionFilter::Flat(&self.chain),
            };
            let mut emptied = !is_dir
                || is_symlink
                || record_doomed_dir_descendants(
                    #[cfg(unix)]
                    sandbox_ref,
                    &self.dest_dir,
                    &rel,
                    &path,
                    self.capture_mode,
                    &mut filter,
                    &mut kept,
                    &mut subtree,
                    &mut failures,
                );
            if self.collect_only && !failures.is_empty() {
                // upstream: generator.c:2419 - --delete-delay lists a doomed
                // directory only when do_delayed_deletions() removes it, so the
                // failure belongs to that later pass, not to this decision.
                failures.clear();
                kept.clear();
                subtree.clear();
                emptied = true;
            }
            scan.listing_failures.append(&mut failures);

            let mode = victim_mode(
                self.capture_mode,
                #[cfg(unix)]
                sandbox_ref,
                &self.dest_dir,
                &rel,
                &path,
                is_dir,
                is_symlink,
            );
            let doomed = (!(emptied && subtree.is_empty() && kept.is_empty())).then(|| {
                Box::new(DoomedDir {
                    subtree,
                    kept,
                    emptied,
                })
            });
            scan.victims.push(PlannedVictim {
                name,
                is_dir,
                is_symlink,
                mode,
                doomed,
            });
        }
        if self.backup_dir.is_some() {
            scan.chain = local_chain;
        }
        scan.dir_relative = dir_relative;
        scan.dest_path = dest_path;
        scan
    }

    /// Removes one directory's victims as the scan decided them, returning
    /// the counts and the entries to itemize.
    ///
    /// upstream: delete.c:delete_item() for each victim, in delete_in_dir()'s
    /// order.
    fn apply(&self, scan: DirScan) -> (DeleteStats, Vec<DeletedEntry>, Vec<ListingFailure>) {
        #[cfg(unix)]
        let sandbox_ref = self.sandbox.as_deref();
        let mut stats = DeleteStats::new();
        let mut deleted_paths = Vec::new();
        let mut late_failures = Vec::new();
        let DirScan {
            dir_relative,
            dest_path,
            victims,
            listing_failures,
            mut chain,
            ..
        } = scan;
        // The full path is rebuilt in one reused buffer; the relative path is
        // owned because the itemized entry keeps it.
        let mut path = dest_path;
        let mut leaf_pushed = false;
        for victim in victims {
            let PlannedVictim {
                name,
                is_dir,
                is_symlink,
                mode,
                doomed,
            } = victim;
            if leaf_pushed {
                path.pop();
            }
            path.push(&name);
            leaf_pushed = true;
            let rel = if dir_relative.as_os_str() == "." {
                PathBuf::from(name)
            } else {
                dir_relative.join(&name)
            };
            let DoomedDir {
                mut subtree,
                mut kept,
                mut emptied,
            } = doomed.map_or_else(DoomedDir::leaf, |doomed| *doomed);
            if self.backup_dir.is_some()
                && is_dir
                && !is_symlink
                && !self.collect_only
                && !self.dry_run
            {
                // upstream: generator.c:364-368, delete.c:109 - a directory
                // victim is listed when its turn comes, so it holds whatever an
                // earlier victim's backup put into it. Only a --backup-dir can
                // place one there.
                let mut filter = match chain.as_mut() {
                    Some(chain) => DeletionFilter::PerDir(chain),
                    None => DeletionFilter::Flat(&self.chain),
                };
                let mut failures = Vec::new();
                subtree.clear();
                kept.clear();
                emptied = record_doomed_dir_descendants(
                    #[cfg(unix)]
                    sandbox_ref,
                    &self.dest_dir,
                    &rel,
                    &path,
                    self.capture_mode,
                    &mut filter,
                    &mut kept,
                    &mut subtree,
                    &mut failures,
                );
                late_failures.extend(failures.into_iter().filter(|failure| {
                    !listing_failures
                        .iter()
                        .any(|listed| listed.path == failure.path)
                }));
            }
            if !emptied {
                // upstream: delete.c:178-180 - FINFO for each directory a
                // protected or unlistable child keeps; never counted. Queued
                // as entries so order_deletions_upstream places each notice
                // where delete_dir_contents() prints it, among the removals.
                kept.push(rel.clone());
                subtree.extend(kept.drain(..).map(|dir| DeletedEntry {
                    rel: dir,
                    is_dir: true,
                    is_symlink: false,
                    mode: 0,
                    removal: Removal::NotEmpty,
                }));
            }
            // upstream: delete.c:delete_item() emits this at `DEBUG_GTE(DEL, 2)`
            // just before removing the entry.
            debug_log!(Del, 2, "delete_item({}) mode={:o}", path.display(), mode);

            let backup_policy = VictimBackupPolicy {
                enabled: self.backup_enabled,
                backup_dir: self.backup_dir.as_deref(),
                suffix: &self.backup_suffix,
                metadata_opts: &self.metadata_opts,
                backup_dir_cache: &self.backup_dir_cache,
            };
            // upstream: generator.c:386 `delete_during == 2` records the victim
            // via remember_delete() and defers the unlink; in collect_only mode
            // the entry is only recorded so the physical removal runs later in
            // do_delayed_deletions().
            if self.collect_only || self.dry_run {
                for recorded in subtree.iter().filter(|v| v.is_removed()) {
                    count_deletion(&mut stats, recorded.is_dir, recorded.is_symlink);
                }
                deleted_paths.extend(subtree);
                if emptied {
                    count_deletion(&mut stats, is_dir, is_symlink);
                    deleted_paths.push(DeletedEntry {
                        rel,
                        is_dir,
                        is_symlink,
                        mode,
                        removal: Removal::Removed,
                    });
                }
                continue;
            }
            let removal = if !emptied {
                // The directory a protected descendant keeps stays; only its
                // recorded victims go.
                remove_recorded_victims(
                    #[cfg(unix)]
                    sandbox_ref,
                    &self.dest_dir,
                    &mut subtree,
                    &backup_policy,
                    false,
                );
                None
            } else if is_dir && !is_symlink {
                remove_doomed_dir(
                    #[cfg(unix)]
                    sandbox_ref,
                    &self.dest_dir,
                    &rel,
                    &path,
                    &mut subtree,
                    &backup_policy,
                )
            } else {
                // upstream: delete.c:228-237 - back up the file victim (when
                // --backup) before unlinking it. SEC-1.q2 audit row #7: the
                // fallback unlink still routes through the sandbox dirfd.
                #[cfg(unix)]
                let result = super::backup::remove_file_victim(
                    self.backup_enabled,
                    self.backup_dir.as_deref(),
                    &self.backup_suffix,
                    &path,
                    &rel,
                    &self.dest_dir,
                    sandbox_ref,
                    &self.metadata_opts,
                    &self.backup_dir_cache,
                );
                #[cfg(not(unix))]
                let result = super::backup::remove_file_victim(
                    self.backup_enabled,
                    self.backup_dir.as_deref(),
                    &self.backup_suffix,
                    &path,
                    &self.dest_dir,
                    &self.metadata_opts,
                    &self.backup_dir_cache,
                );
                Removal::of(result)
            };
            // upstream: delete_item() bumps stats.deleted_* once per removed
            // entry.
            for removed in subtree.iter().filter(|v| v.is_removed()) {
                count_deletion(&mut stats, removed.is_dir, removed.is_symlink);
            }
            deleted_paths.extend(subtree);
            if let Some(removal) = removal {
                if removal.is_removed() {
                    count_deletion(&mut stats, is_dir, is_symlink);
                }
                // Lines are emitted after the parallel pass, in upstream's
                // order (see `order_deletions_upstream`), so the unlinks stay
                // parallel.
                deleted_paths.push(DeletedEntry {
                    rel,
                    is_dir,
                    is_symlink,
                    mode,
                    removal,
                });
            }
        }
        (stats, deleted_paths, late_failures)
    }
}

/// Whether a scan failure is a fail-loud security boundary rather than an
/// upstream-parity class.
///
/// `true` for ELOOP from a TOCTOU swap, EOPNOTSUPP / `Unsupported` from a
/// sandbox-anchored refusal, ENOTDIR from a planted file on the scan target
/// and EPERM from a chattr-immutable target. `false` for the classes
/// upstream handles in-band: EACCES (reported, IOERR_GENERAL) and NotFound
/// (skipped silently).
///
/// # Upstream Reference
///
/// - `flist.c:2378-2385` - a failed opendir is skipped silently on `ENOENT`
///   and otherwise reported with IOERR_GENERAL.
const fn is_fail_loud(kind: io::ErrorKind) -> bool {
    !matches!(
        kind,
        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
    )
}

/// Whether `path` exists on a filesystem outside `devs`.
///
/// A missing directory is inside: upstream gives a directory it failed to stat
/// the current boundary device (generator.c:1915-1916).
#[cfg(unix)]
fn outside_filesystems(path: &Path, devs: &std::collections::HashSet<u64>) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|meta| !devs.contains(&meta.dev()))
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
/// - `flist.c:1569` - `one_file_system && st.st_dev != filesystem_dev` sets
///   `FLAG_MOUNT_DIR` on the dest dirlist entry.
/// - `generator.c:331` - `delete_in_dir()` skips a `FLAG_MOUNT_DIR` directory.
#[cfg(unix)]
fn crosses_mount_boundary(boundary_dev: u64, entry_dev: u64) -> bool {
    entry_dev != boundary_dev
}

/// Tests for the server-vs-local routing of a deletion notification, encoding
/// the upstream `log.c:951-959` gate: a server generator at protocol >= 29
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
    /// `log.c:868-874` picks one FCLIENT format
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
        // upstream: log.c:951 - the MSG_DELETED path requires protocol >= 29.
        emit_delete_notification(&mut w, Path::new("foo"), false, true, 28, false);

        assert!(w.deleted.is_empty(), "proto 28 must not send MSG_DELETED");
        assert_eq!(del_events(), vec!["deleting foo".to_owned()]);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// EDG-SANDBOX.A/B contract test: discrimination between the
    /// upstream-parity non-fatal classes (EACCES, NotFound) and the
    /// fail-loud security boundaries (everything else).
    ///
    #[test]
    fn fail_loud_classes_are_told_apart_from_the_in_band_ones() {
        // upstream: flist.c:2378-2385 - EACCES is reported in-band and
        // NotFound is skipped silently.
        assert!(!is_fail_loud(io::ErrorKind::PermissionDenied));
        assert!(!is_fail_loud(io::ErrorKind::NotFound));

        // ELOOP is the canonical fail-loud sandbox-class error: a
        // mid-syscall symlink swap on the leaf surfaces as ELOOP under
        // `openat2(RESOLVE_NO_SYMLINKS)` (Linux) and `openat(O_NOFOLLOW)`
        // on the path-based fallback. ENOTDIR is a planted file at the scan
        // target; EOPNOTSUPP is the sandbox-anchored refusal.
        for errno in [
            fast_io::errno::ELOOP,
            fast_io::errno::ENOTDIR,
            fast_io::errno::EOPNOTSUPP,
        ] {
            let kind = io::Error::from_raw_os_error(errno).kind();
            assert!(is_fail_loud(kind), "errno {errno} must stay fail-loud");
        }
    }

    /// The sweep holds a whole window of scans (the `ParallelOp::Deletion`
    /// batch, 64 directories) before it removes anything, so one planned
    /// victim must stay small: the leaf name, the flags, the mode and a
    /// pointer, with the paths rebuilt at removal time. Two owned paths per
    /// victim cost the push receiver 1.4 MB on 2,000 directories of 100
    /// files each.
    #[test]
    fn a_planned_victim_holds_its_name_and_a_pointer() {
        assert!(
            std::mem::size_of::<PlannedVictim>()
                <= std::mem::size_of::<std::ffi::OsString>() + 2 * std::mem::size_of::<usize>(),
            "PlannedVictim is {} bytes",
            std::mem::size_of::<PlannedVictim>()
        );
    }

    /// A directory whose own listing fails is swept as empty, and every class
    /// but `ENOENT` stops the later sweeps: the permission class with the
    /// `opendir` line, the sandbox refusal classes silently (EDG-SANDBOX.A).
    ///
    /// upstream: flist.c:2378-2385 with generator.c:339-346.
    #[test]
    fn an_unlisted_directory_scan_stops_deletion_unless_it_vanished() {
        let path = Path::new("/dst/a");

        let eloop = DirScan::unlisted(path, io::Error::from_raw_os_error(fast_io::errno::ELOOP));
        assert!(eloop.victims.is_empty());
        assert!(eloop.listing_failures.is_empty());
        assert!(eloop.stops_deletion(), "ELOOP must still set IOERR_GENERAL");

        let eacces = DirScan::unlisted(path, io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(eacces.victims.is_empty());
        assert_eq!(eacces.listing_failures.len(), 1);
        assert_eq!(eacces.listing_failures[0].path, path);
        assert_eq!(
            eacces.listing_failures[0].error.kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(eacces.stops_deletion());

        let enotdir = DirScan::unlisted(path, io::Error::from_raw_os_error(fast_io::errno::ENOTDIR));
        assert_eq!(
            enotdir.listing_failures.len(),
            1,
            "a delete listing has no FLAG_PERHAPS_DIR, so ENOTDIR prints the opendir line"
        );
        assert!(enotdir.stops_deletion());

        let gone = DirScan::unlisted(path, io::Error::from(io::ErrorKind::NotFound));
        assert!(
            !gone.stops_deletion(),
            "a vanished directory is skipped silently"
        );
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
    /// upstream: flist.c:1719 (`st.st_dev != filesystem_dev` -> FLAG_MOUNT_DIR),
    /// generator.c:331 (delete_in_dir skips it).
    #[test]
    fn mount_boundary_predicate_preserves_foreign_device_entries() {
        const ROOT_DEV: u64 = 0x10;

        // Same device as the transfer root: on-filesystem, safe to delete.
        assert!(
            !crosses_mount_boundary(ROOT_DEV, ROOT_DEV),
            "an entry on the transfer-root device must remain deletable",
        );

        // Different device: a mounted filesystem the delete pass must preserve.
        assert!(
            crosses_mount_boundary(ROOT_DEV, 0x20),
            "an entry on a foreign device is a mount point and must be preserved",
        );
        assert!(
            crosses_mount_boundary(ROOT_DEV, 0),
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
    /// upstream: delete.c:80-109 delete_dir_contents() logs each child before
    /// the enclosing directory (delete.c:178-181 delete_item->log_delete).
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
    /// delete.c:98-101 recurses `delete_dir_contents()` into a child dir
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
            false,
            &mut DeletionFilter::Flat(&filters::FilterChain::empty()),
            &mut Vec::new(),
            &mut out,
            &mut Vec::new(),
        );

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
