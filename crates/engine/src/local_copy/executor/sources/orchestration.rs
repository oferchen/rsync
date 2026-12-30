//! Top-level source processing orchestration and deferred operation flushing.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use protocol::flist::{FileEntry, compare_file_entries};

use crate::local_copy::alt_basis::check_alt_basis_dirs;
use crate::local_copy::overrides::device_identifier;
use crate::local_copy::{
    CopyContext, CopyOutcome, DeleteTiming, DestinationConflict, DestinationEntry, LocalCopyAction,
    LocalCopyArgumentError, LocalCopyChangeSet, LocalCopyError, LocalCopyErrorKind,
    LocalCopyExecution, LocalCopyMetadata, LocalCopyOptions, LocalCopyPlan, LocalCopyRecord,
    LocalCopyRecordHandler, SourceSpec, delete_extraneous_entries, files_from_base_failure,
};

use super::super::delete_named_entry;
use super::super::destination_directory_metadata;
use super::super::non_empty_path;
use super::super::refuse_populated_directory;
use super::super::{ParentVisit, open_listed_parent};
use super::super::{
    emit_cannot_convert_filename, name_is_convertible, transcode_filename_component,
};
use super::delete_pass::{listed_name, note_missing_operands, note_operand_read_errors};
#[cfg(unix)]
use super::delete_pass::{note_covered_operands, note_delete_pass_dirs};
use super::destination::{
    created_destination_entry, ensure_destination_directory, enter_destination,
    make_single_entry_parent, query_destination_state,
};
use super::file_total::{FileTotal, file_total, listed_operands, parse_operand_merge_files};
use super::handlers::{
    capture_implied_parent, handle_directory_contents_copy, handle_directory_copy,
    handle_non_directory_source,
};
use super::metadata::{compute_relative_paths, fetch_source_metadata, operand_stat_path};
use super::types::{DestinationState, SourceMetadataResult, SourceProcessingContext};

/// Returns the current time truncated to whole seconds since the Unix epoch.
///
/// Mirrors upstream's `time(NULL)` (main.c:353,2087), whose `time_t` result has
/// whole-second resolution. The transfer rate uses the integer difference of
/// two such marks (main.c:448), so the wall-clock span must be captured the same
/// way. A clock that reads before the epoch (never expected in practice) yields
/// `0` rather than panicking.
fn whole_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since_epoch| since_epoch.as_secs())
}

/// Returns the operands in the order the local-copy executor should process
/// them so multi-operand itemize / `--list-only` output matches upstream.
///
/// upstream: flist.c:3718 flist_sort_and_clean() sorts the COMBINED
/// multi-source file list with f_name_cmp before the generator itemizes it, so
/// top-level operands are emitted in name order, not command-line order. oc's
/// per-directory walk already emits each operand's subtree in f_name_cmp order,
/// and a directory sorts contiguously with its own contents (no top-level
/// sibling can slot between a directory and its children), so reproducing
/// upstream's global order only requires ordering the operands themselves with
/// the same comparator the network generator applies to its flist
/// (`protocol::flist::compare_file_entries`, transfer `generator/file_list`).
///
/// Scope: applied only when every operand contributes a single NAMED top-level
/// entry - a non-`--relative` transfer with no trailing-slash / copy-contents
/// operand. A copy-contents operand splays its CONTENTS across the destination
/// root, which upstream interleaves across operands by content name; that is
/// handled by [`merged_contents_worklist`] instead, so those transfers never
/// reach this comparator. `--relative` operands carry implied parent
/// directories whose ordering is handled during emission, so they are left
/// untouched. Reordering is a pure output-ordering change: the destination
/// result is byte-identical, the `--delete` keep-set is order-independent, and
/// dir creation simply follows the same sorted order upstream uses.
fn ordered_operands(sources: &[SourceSpec], relative_paths: bool) -> Vec<&SourceSpec> {
    let mut ordered: Vec<&SourceSpec> = sources.iter().collect();
    let reorderable = sources.len() > 1
        && !relative_paths
        && sources.iter().all(|source| !source.copy_contents());
    if reorderable {
        ordered.sort_by(|a, b| compare_operand_names(a, b));
    }
    ordered
}

/// Builds the work list of a transfer whose operands are not merged by content.
///
/// upstream: flist.c:3030-3064 - send_file_list() stats each operand in
/// command-line order and reports one it cannot read (`link_stat ... failed`)
/// or a directory it will not send (`skipping directory`) right there, once
/// per occurrence, before the list is sorted (flist.c:3162) and before
/// anything is transferred. An operand that reaches no file list contributes
/// nothing but that notice, so those run first, in the order given and a
/// repeated one each time; the listed operands follow in [`ordered_operands`]
/// order. A repeat costs the one `link_stat()` upstream also spends on it.
fn operand_worklist(
    plan: &LocalCopyPlan,
    listed: &HashSet<(&Path, bool)>,
    relative_paths: bool,
) -> Vec<SourceSpec> {
    let sources = plan.sources();
    let unlisted = plan
        .operand_order()
        .iter()
        .map(|&index| &sources[index])
        .filter(|source| !listed.contains(&source.key()));
    let ordered = ordered_operands(sources, relative_paths)
        .into_iter()
        .filter(|source| listed.contains(&source.key()));
    unlisted.chain(ordered).cloned().collect()
}

/// Compares two named operands with the flist sort comparator upstream applies
/// to top-level entries: directories compare as `name/` and a file sorts before
/// a same-prefixed directory, exactly as `compare_file_entries` orders the
/// generator's flist.
fn compare_operand_names(a: &SourceSpec, b: &SourceSpec) -> Ordering {
    compare_file_entries(&operand_sort_entry(a), &operand_sort_entry(b))
}

/// Models an operand as a top-level flist entry (its destination basename plus
/// its on-disk directory-ness) purely for ordering.
///
/// link_stat (lstat) semantics: a directory operand is a directory; a symlink
/// operand is not (upstream keeps the symlink's own name in the flist). An
/// operand that has vanished or cannot be stat'd is ordered as a file;
/// `process_single_source` reports its `link_stat` failure downstream.
fn operand_sort_entry(source: &SourceSpec) -> FileEntry {
    let name = source
        .path()
        .file_name()
        .map_or_else(|| source.path().to_path_buf(), PathBuf::from);
    if fs::symlink_metadata(source.path()).is_ok_and(|meta| meta.is_dir()) {
        FileEntry::new_directory(name, 0o755)
    } else {
        FileEntry::new_file(name, 0, 0o644)
    }
}

/// A destination-root entry synthesized from the union of every copy-contents
/// source's immediate children, deduplicated by name.
struct MergedRootEntry {
    /// `true` when the winning entry is a directory (lstat semantics).
    is_dir: bool,
    /// The child's basename, the destination path component and sort key.
    name: OsString,
    /// The contributing source paths in command-line order. A file keeps only
    /// the first (upstream's dedup keeps the first operand's copy); a directory
    /// keeps every contributor so their contents merge under one dest dir.
    paths: Vec<PathBuf>,
}

/// Builds the merged, globally-sorted work list for a multi-source COPY-CONTENTS
/// transfer, or `None` when the transfer is not that shape (the caller then
/// falls back to [`ordered_operands`]).
///
/// upstream: flist.c:2827 send_file_list() accumulates every source operand into
/// ONE file list; a trailing-slash / copy-contents operand contributes its
/// immediate CHILDREN (send_directory, flist.c:3103) rather than its own name,
/// and flist.c:3707 flist_sort_and_clean() then sorts the combined list with
/// f_name_cmp before the generator itemizes it. Two copy-contents sources
/// therefore interleave their contents by child name (files before dirs at each
/// level) instead of being emitted one operand's subtree at a time. This
/// function reproduces that by flattening each source's immediate children into
/// synthetic named operands (each mapping to `dest/<child>` exactly as the child
/// would under upstream), deduplicating by name - a file keeps the first
/// operand's copy (flist_sort_and_clean drops the later duplicate), a directory
/// keeps every contributor so their contents merge - and sorting with the same
/// f_name_cmp comparator via [`compare_file_entries`].
///
/// Scope is deliberately narrow so no other feature's semantics shift: it
/// engages only for a non-`--relative`, directory-transferring (`xfer_dirs`:
/// `-r`, `-d`, or a bare `--list-only`), plain copy of >= 2
/// copy-contents sources with no batch writer (whose wire format is built by
/// the per-source walk) and no `--one-file-system` (whose mount-point pruning
/// keys off each source root's device). A fresh destination under `--dry-run`
/// also falls back, since the synthesized `cd ./` root row is emitted from the
/// on-disk root the dry run never creates. Every excluded shape keeps
/// command-line order, exactly as before. A `--delete` run engages too: the
/// destination-root sweep the bypassed whole-root walk would have owned is
/// driven explicitly by [`merged_root_delete_pass`], with the merged entry
/// names as the keep set - mirroring upstream, where the root's
/// `delete_in_dir()` keys off the same combined flist the transfer uses.
fn merged_contents_worklist(
    context: &CopyContext,
    plan: &LocalCopyPlan,
    destination_root_created: bool,
) -> Result<Option<Vec<SourceSpec>>, LocalCopyError> {
    let sources = plan.sources();
    let engaged = sources.len() > 1
        && sources.iter().all(SourceSpec::copy_contents)
        && !context.sender_options().relative_paths_enabled()
        && context.xfer_dirs_enabled()
        && !context.sender_options().one_file_system_enabled()
        && context.options().get_batch_writer().is_none()
        && !(destination_root_created && context.mode().is_dry_run());
    if !engaged {
        return Ok(None);
    }

    let destination_root = plan.destination_spec().path();
    let mut order: Vec<MergedRootEntry> = Vec::new();
    let mut index: HashMap<OsString, usize> = HashMap::new();

    for source in sources {
        let read_dir = match fs::read_dir(source.path()) {
            Ok(read_dir) => read_dir,
            // A source that is not a readable directory (vanished, a file given a
            // trailing slash, permission denied) cannot be merged. Abandon the
            // merged path so the per-source loop surfaces the exact upstream
            // error / continuation semantics for it.
            Err(_) => return Ok(None),
        };
        for entry in read_dir {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => return Ok(None),
            };
            let path = entry.path();
            // Never descend into our own output: skip a child that IS the
            // destination root (mirrors the per-directory retain in the
            // recursive walk).
            if path == destination_root && !context.list_only_enabled() {
                continue;
            }
            let name = entry.file_name();
            let is_dir = match fs::symlink_metadata(&path) {
                Ok(meta) => meta.file_type().is_dir(),
                Err(_) => return Ok(None),
            };
            match index.get(&name) {
                None => {
                    index.insert(name.clone(), order.len());
                    order.push(MergedRootEntry {
                        is_dir,
                        name,
                        paths: vec![path],
                    });
                }
                Some(&existing) => {
                    let merged = &mut order[existing];
                    // upstream: flist.c:3710-3728 - "If one is a dir and the
                    // other is not, we want to keep the dir because it might
                    // have contents in the list. Otherwise keep the first one."
                    // Same-named directories merge their contents under one
                    // dest dir; without recursion a directory contributes only
                    // its own entry, so the first operand's one stands for all.
                    match (merged.is_dir, is_dir) {
                        (false, true) => {
                            merged.is_dir = true;
                            merged.paths = vec![path];
                        }
                        (true, true) if context.recursive_enabled() => merged.paths.push(path),
                        _ => {}
                    }
                }
            }
        }
    }

    // Sort with the generator's f_name_cmp: non-directories before directories,
    // then bytewise name. Contributors to a merged directory keep command-line
    // order so their subtrees recurse in operand order under the shared dest dir.
    order.sort_by(|a, b| compare_file_entries(&merged_sort_entry(a), &merged_sort_entry(b)));

    let mut worklist = Vec::new();
    for entry in order {
        for path in entry.paths {
            worklist.push(SourceSpec::from_child_path(path));
        }
    }
    Ok(Some(worklist))
}

/// Models a merged root entry as a flist entry for f_name_cmp ordering.
fn merged_sort_entry(entry: &MergedRootEntry) -> FileEntry {
    let name = PathBuf::from(&entry.name);
    if entry.is_dir {
        FileEntry::new_directory(name, 0o755)
    } else {
        FileEntry::new_file(name, 0, 0o644)
    }
}

/// What the cross-source pre-scan learned about destination directories that
/// several source operands feed. See [`build_cross_source_overlap`].
#[derive(Default)]
struct CrossSourceOverlap {
    /// Per destination directory, the union of every contributor's entry names.
    keep: HashMap<PathBuf, Vec<OsString>>,
    /// Destinations one operand names as a directory and another as a
    /// non-directory.
    directory_wins: Vec<PathBuf>,
}

/// Depth bound for the cross-source overlap pre-scan, mirroring the recursive
/// executor's own nesting cap so a pathological (e.g. bind-mount-looped) tree
/// cannot recurse unboundedly.
const CROSS_SCAN_MAX_DEPTH: usize = 1000;

/// Builds the cross-source keep map for a multi-source `--delete` transfer:
/// for each destination directory that MORE THAN ONE source operand
/// contributes to, the union of every contributor's entry names.
///
/// upstream: flist.c:2827 send_file_list() accumulates every source operand
/// into ONE flist, so a `delete_in_dir()` sweep (generator.c:2362-2365 during,
/// generator.c:425-457 do_delete_pass for before/after) can never remove an
/// entry any operand supplies, in any operand order. oc walks each source
/// live; this pre-scan reproduces the shared-flist invariant so a sweep run
/// from one operand's walk protects every sibling operand's entries. Only the
/// OVERLAP is scanned: the destination root (every operand contributes there)
/// and destination directories fed by >= 2 source directories (a trailing-
/// slash operand's subdir shared with another operand's same-named subdir, or
/// same-named named-directory operands). A directory only one source feeds
/// needs no cross protection - its own walk's keep list is already complete.
///
/// Names are recorded as raw (filter-unaware) enumerations; the sweep still
/// applies delete filters to each destination candidate, so the map can only
/// widen protection, never delete more. Unreadable directories are skipped
/// here - the transfer walk surfaces their errors, and an I/O error blocks
/// the delete pass anyway (generator.c:365-372).
///
/// The same scan finds every destination one operand names as a directory and
/// another as a non-directory. upstream: flist.c:3710-3714 keeps the directory
/// "because it might have contents in the list", so the non-directory is never
/// transferred, itemized or counted, whichever operand names it.
fn build_cross_source_overlap(
    context: &CopyContext,
    plan: &LocalCopyPlan,
    destination_root: &Path,
) -> CrossSourceOverlap {
    let mut overlap = CrossSourceOverlap::default();
    let mut root_non_dirs: HashSet<OsString> = HashSet::new();
    let mut root_names: Vec<OsString> = Vec::new();
    let mut seen_root: HashSet<OsString> = HashSet::new();
    // Destination-root child name -> the source DIRECTORIES that feed it.
    let mut groups: HashMap<OsString, Vec<PathBuf>> = HashMap::new();

    for source in plan.sources() {
        if source.copy_contents() {
            let Ok(read_dir) = fs::read_dir(source.path()) else {
                continue;
            };
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path == destination_root {
                    continue;
                }
                let name =
                    transcode_filename_component(&entry.file_name(), context.options().iconv())
                        .into_owned();
                if seen_root.insert(name.clone()) {
                    root_names.push(name.clone());
                }
                // The entry's own type, not its target's: a symlink to a
                // directory is not a directory, matching the walker. Read from
                // the directory entry, so no stat call is made per name.
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    groups.entry(name).or_default().push(path);
                } else {
                    root_non_dirs.insert(name);
                }
            }
        } else if let Some(name) = source.path().file_name() {
            let name = transcode_filename_component(name, context.options().iconv()).into_owned();
            if seen_root.insert(name.clone()) {
                root_names.push(name.clone());
            }
            if fs::symlink_metadata(source.path()).is_ok_and(|meta| meta.file_type().is_dir()) {
                groups
                    .entry(name)
                    .or_default()
                    .push(source.path().to_path_buf());
            } else {
                root_non_dirs.insert(name);
            }
        }
    }

    for (name, contributors) in groups {
        let destination = destination_root.join(Path::new(&name));
        if root_non_dirs.contains(&name) {
            overlap.directory_wins.push(destination.clone());
        }
        if contributors.len() >= 2 {
            scan_overlap_directory(context, &mut overlap, destination, &contributors, 1);
        }
    }
    overlap
        .keep
        .insert(destination_root.to_path_buf(), root_names);
    overlap
}

/// Records the union of `contributors`' entry names under `dest_dir`, the
/// names a directory wins over a non-directory, and recurses into
/// subdirectories that >= 2 contributors share. See
/// [`build_cross_source_overlap`].
fn scan_overlap_directory(
    context: &CopyContext,
    overlap: &mut CrossSourceOverlap,
    dest_dir: PathBuf,
    contributors: &[PathBuf],
    depth: usize,
) {
    if depth > CROSS_SCAN_MAX_DEPTH {
        return;
    }
    let mut names: Vec<OsString> = Vec::new();
    let mut seen: HashSet<OsString> = HashSet::new();
    let mut non_dirs: HashSet<OsString> = HashSet::new();
    let mut child_groups: HashMap<OsString, Vec<PathBuf>> = HashMap::new();
    for dir in contributors {
        let Ok(read_dir) = fs::read_dir(dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let name = transcode_filename_component(&entry.file_name(), context.options().iconv())
                .into_owned();
            if seen.insert(name.clone()) {
                names.push(name.clone());
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                child_groups.entry(name).or_default().push(entry.path());
            } else {
                non_dirs.insert(name);
            }
        }
    }
    for (name, group) in child_groups {
        let destination = dest_dir.join(Path::new(&name));
        if non_dirs.contains(&name) {
            overlap.directory_wins.push(destination.clone());
        }
        if group.len() >= 2 {
            scan_overlap_directory(context, overlap, destination, &group, depth + 1);
        }
    }
    overlap.keep.insert(dest_dir, names);
}

/// Runs (or defers) the destination-root delete sweep for the merged
/// copy-contents work list, which bypasses the per-source whole-root walk that
/// would otherwise own it.
///
/// upstream: the root directory of a trailing-slash transfer is the flist's
/// "." entry; `--delete-before` sweeps it in do_delete_pass()
/// (generator.c:425-457) and `--delete`/`--delete-during` in the generator's
/// first directory visit (generator.c:2362-2365) - both BEFORE the root's
/// children transfer, and both keyed off the combined flist. `--delete-after`
/// and `--delete-delay` sweep it after the transfers (generator.c:3451-3452).
/// The keep set is the merged work list's entry names - the same names the
/// combined flist would carry for the root.
fn merged_root_delete_pass(
    context: &mut CopyContext,
    destination_path: &Path,
    worklist: &[SourceSpec],
    timing: DeleteTiming,
) -> Result<(), LocalCopyError> {
    let mut names: Vec<OsString> = Vec::new();
    let mut seen: HashSet<OsString> = HashSet::new();
    for entry in worklist {
        if let Some(name) = entry.path().file_name() {
            let name = transcode_filename_component(name, context.options().iconv()).into_owned();
            if seen.insert(name.clone()) {
                names.push(name);
            }
        }
    }
    match timing {
        DeleteTiming::Before | DeleteTiming::During => {
            // upstream: generator.c:365-372 - an I/O error suppresses the
            // delete pass unless --ignore-errors; the sweep marker keeps a
            // later frame from re-sweeping the root.
            if !context.delete_pass_blocked_by_io_error()
                && context.mark_directory_swept(destination_path)
            {
                delete_extraneous_entries(context, destination_path, None, &names)?;
            }
        }
        DeleteTiming::After | DeleteTiming::Delay => {
            context.defer_deletion(destination_path.to_path_buf(), None, names);
        }
    }
    Ok(())
}

/// Accounts for the transfer root "." of a merged copy-contents transfer: it
/// counts the per-source "." entries and emits the single displayed root row.
///
/// The per-source recursive walk owns both for the command-line path (the root
/// frame in recursive/mod.rs); the merged path bypasses that walk at the root,
/// so replay it here so `--stats`, `--list-only`, `-v`, and `-i` all match.
///
/// COUNT: upstream sorts the combined flist WITHOUT removing duplicates
/// (flist.c:2913-2932), so every trailing-slash operand's own "." entry counts
/// toward "Number of files (dir: N)" even though the display deduplicates them.
/// A single dirA/ dirB/ transfer therefore reports two "." dirs; count one per
/// source here. (Duplicate/colliding subtree entries under repeated or
/// overlapping sources are still display-deduplicated by
/// [`merged_contents_worklist`], so their non-deduplicated count is a tracked
/// follow-up; distinct sources - the common case - match exactly.)
///
/// DISPLAY: the generator lists the root "." once (duplicates are display-
/// deduplicated). A freshly created root itemizes `cd+++++++++ ./`
/// (main.c:878-880 FLAG_DIR_CREATED, generator.c:2289-2290); a pre-existing root
/// emits an unchanged `.d` row shown only under `-vv` / `--list-only` and
/// suppressed under `-i` (generator.c:2305-2307 itemizes the existing "." with
/// no significant flags). The created-dir tally and the `created directory
/// <dest>` notice are already owned by `mark_destination_root_created`.
fn emit_merged_transfer_root(
    context: &mut CopyContext,
    plan: &LocalCopyPlan,
    destination_path: &Path,
    destination_root_created: bool,
) -> Result<(), LocalCopyError> {
    for _ in plan.sources() {
        context.summary_mut().record_directory_total();
    }

    // The displayed "." IS the first operand's source directory (upstream sends
    // each operand's "." into the flist and the display keeps the first), so the
    // listed perms/size/mtime and any `-i` drift are the source root's, not the
    // destination's - mirroring the recursive root frame, which snapshots the
    // source `metadata` and itemizes it against the existing destination.
    let Some(source_root) = plan.sources().first().map(SourceSpec::path) else {
        return Ok(());
    };
    let source_meta = fs::symlink_metadata(source_root)
        .map_err(|error| LocalCopyError::io("inspect source", source_root, error))?;
    let dot = PathBuf::from(".");
    if context.list_only_enabled() {
        context.record_listed_entry(dot, LocalCopyAction::MetadataReused, &source_meta, None);
        return Ok(());
    }
    let snapshot = LocalCopyMetadata::from_metadata(&source_meta, None);
    let snapshot_len = snapshot.len();
    let record = if destination_root_created {
        LocalCopyRecord::new(
            dot,
            LocalCopyAction::DirectoryCreated,
            0,
            Some(snapshot_len),
            Duration::default(),
            Some(snapshot),
        )
        .with_creation(true)
    } else {
        // Existing root: itemize the source "." against the on-disk destination
        // root so an unchanged pair yields an all-dot `.d` row (shown only under
        // -vv / --list-only), exactly as the recursive root frame does.
        let dest_meta = destination_directory_metadata(context.entered_root(), destination_path)
            .map_err(|error| LocalCopyError::io("inspect destination", destination_path, error))?;
        let change_set = LocalCopyChangeSet::for_existing_directory(
            &source_meta,
            &dest_meta,
            &context.metadata_options(),
            context.omit_dir_times_enabled(),
            false,
            false,
            context.options().modify_window(),
        );
        LocalCopyRecord::new(
            dot,
            LocalCopyAction::MetadataReused,
            0,
            Some(snapshot_len),
            Duration::default(),
            Some(snapshot),
        )
        .with_change_set(change_set)
    };
    context.record(record);
    Ok(())
}

/// Entry point for copying all sources to the destination.
///
/// Sets up the copy context, iterates over sources, and handles deferred
/// operations and error rollback.
pub(crate) fn copy_sources(
    plan: &LocalCopyPlan,
    mode: LocalCopyExecution,
    options: LocalCopyOptions,
    handler: Option<&mut dyn LocalCopyRecordHandler>,
) -> Result<CopyOutcome, LocalCopyError> {
    // upstream: main.c:1511 - the local client is the sender and drops to the
    // --copy-as identity before its file list, so nothing at the destination
    // is touched as the original user. Every refusal exits RERR_SYNTAX.
    if let Some(spec) = options.copy_as() {
        ::metadata::become_copy_as_user(spec, "sender").map_err(LocalCopyError::copy_as)?;
    }

    // upstream: main.c:2087 `starttime = time(NULL)` - the transfer rate span
    // is measured between two whole-second time_t marks, not a fractional clock.
    let run_start_secs = whole_unix_seconds();
    let destination_root = plan.destination_spec().path().to_path_buf();
    let mut context = CopyContext::new(mode, options, handler, destination_root);
    context.set_multi_source(plan.sources().len() > 1);
    #[cfg(unix)]
    context.set_operands_out_of_list_order(plan.sources());
    context.set_root_listed(
        context.sender_options().relative_paths_enabled()
            && plan
                .sources()
                .iter()
                .any(|source| source.implied_dot_dir().is_some()),
    );

    // upstream: generator.c:3301-3302 - the generator prints the
    // delta-transmission status once at DEBUG_GTE(FLIST, 1) (first active at
    // -vv), before the per-file generate loop. A local copy renders its name
    // list post-hoc in the CLI, so that notice is emitted there (in
    // `emit_transfer_summary`) to keep it ahead of the list rather than
    // dead-last through the deferred diagnostic flush.

    let result = {
        let context = &mut context;
        (|| -> Result<Option<LocalCopyError>, LocalCopyError> {
            // upstream: flist.c:2876-2880 - the sender enters the source
            // argument before it reads the list, so a failure here leaves the
            // destination untouched.
            if let Some(base) = plan.empty_list_base()
                && let Some(error) = files_from_base_failure(base)
            {
                return Err(LocalCopyError::files_from_base_failed(base, error));
            }
            refuse_parent_dir_operands(context.options(), plan)?;
            let multiple_sources = plan.sources().len() > 1;
            let destination_path = plan.destination_spec().path();
            // upstream: main.c:754 get_local_name() returns NULL under list_only,
            // so the destination operand is never examined or created. Model it
            // as an existing directory: every operand keeps its source name and
            // no pre-flight mkdir fires.
            let mut destination_state = if context.list_only_enabled() {
                DestinationState {
                    exists: true,
                    is_dir: true,
                    symlink_to_dir: false,
                }
            } else {
                query_destination_state(destination_path, context.mkpath_enabled())?
            };
            // upstream: main.c:803 get_local_name() - `do_stat(dest_path)`
            // follows a symlink, so a link to a directory is entered as one
            // whether or not --keep-dirlinks is set.
            if destination_state.symlink_to_dir {
                destination_state.is_dir = true;
            }

            // upstream: main.c:871-876 - the receiver pre-flight-mkdirs the
            // destination root, flags the synthetic "." flist entry with
            // FLAG_DIR_CREATED, and emits `created directory %s\n` when
            // INFO_GTE(NAME, 1) || stdout_format_has_i. Surface the same
            // signal here so the CLI itemize gate (rendered in
            // emit_transfer_summary) and the synthesized `cd+++++++++ ./`
            // root record (rendered by copy_directory_recursive) both fire.
            let operands = listed_operands(context, plan);
            parse_operand_merge_files(context, &operands)?;
            let mut destination_root_created = false;
            let mkpath = context.mkpath_enabled();
            // upstream: main.c:1562 - get_local_name() runs only after the whole
            // first file list is built, so every sender notice (`link_stat`,
            // `skipping directory`) precedes a failure to enter the destination.
            // Each such failure is held here and reported after the operand loop.
            let mut entry_error = None;
            if plan.destination_spec().force_directory() {
                destination_root_created |= defer_entry_failure(
                    create_destination_directory(
                        destination_path,
                        &mut destination_state,
                        context.mode(),
                        mkpath,
                    ),
                    &mut entry_error,
                )?;
            }

            // upstream: main.c:807-922 get_local_name() - decided ONCE from the
            // first file list before anything is transferred. A destination
            // that is not a directory receives more than one entry only as a
            // new directory (main.c:834-839, main.c:857-875); a single entry is
            // written under the destination's own name, from inside its parent
            // (main.c:840-845, main.c:897-922).
            if !destination_state.is_dir && !plan.destination_spec().force_directory() {
                match file_total(context, &operands)? {
                    FileTotal::Many => {
                        if destination_state.exists {
                            return Err(LocalCopyError::destination_conflict(
                                DestinationConflict::MoreThanOneFile,
                            ));
                        }
                        destination_root_created |= defer_entry_failure(
                            create_destination_directory(
                                destination_path,
                                &mut destination_state,
                                context.mode(),
                                mkpath,
                            ),
                            &mut entry_error,
                        )?;
                    }
                    FileTotal::AtMostOne(listed) => {
                        if destination_state.exists && listed.is_some_and(|listed| listed.is_dir) {
                            return Err(LocalCopyError::destination_conflict(
                                DestinationConflict::DirectoryOverNonDirectory,
                            ));
                        }
                        entry_error =
                            enter_single_entry_parent(context, destination_path, mkpath).err();
                    }
                }
            }

            // upstream: main.c:809-813 - an existing destination directory is
            // entered with `change_dir#1`. A dry run that only pretended to
            // create it skips the chdir (main.c:882-889), and a listing has no
            // destination (main.c:754).
            if destination_state.is_dir
                && !destination_root_created
                && entry_error.is_none()
                && !context.list_only_enabled()
            {
                entry_error = enter_destination(destination_path, DestinationEntry::Existing).err();
            }
            if entry_error.is_none()
                && enters_root(&destination_state, destination_root_created, context.mode())
                && !context.list_only_enabled()
            {
                entry_error = context.mark_root_entered().err().map(|error| {
                    let entry = DestinationEntry::Existing;
                    LocalCopyError::destination_entry_failed(entry, destination_path, error)
                });
            }
            // upstream: main.c:1362-1364 do_server_recv() - a local copy's
            // receiver runs get_local_name(), then check_alt_basis_dirs(), on
            // an empty file list too; only a pull client skips both
            // (main.c:1561). A basis named relative to a destination this run
            // created is stat'ed through that directory. A refused destination
            // never reaches the check.
            if entry_error.is_none() {
                let dry_run = context.mode().is_dry_run();
                let (curr_dir, dest_dir_pending) = if context.list_only_enabled() {
                    (Path::new(""), false)
                } else if destination_state.is_dir {
                    (destination_path, dry_run && destination_root_created)
                } else {
                    // upstream: main.c:897-917 - a single entry is written from
                    // its parent, which a `--mkpath` dry run did not create.
                    let parent = destination_path.parent().unwrap_or(Path::new(""));
                    let pending =
                        dry_run && mkpath && !parent.as_os_str().is_empty() && !parent.is_dir();
                    (parent, pending)
                };
                check_alt_basis_dirs(
                    context.options().reference_directories(),
                    curr_dir,
                    dest_dir_pending,
                );
            }
            let listed_sources: HashSet<(&Path, bool)> = operands
                .iter()
                .map(|operand| plan.sources()[operand.index].key())
                .collect();

            // upstream: main.c:871-882 - the pre-flight mkdir always prints
            // `created directory <dest>`, but only sets FLAG_DIR_CREATED on the
            // flist top entry (and thus counts the root as a created dir) when
            // that entry's basename is "." - i.e. a copy-contents transfer whose
            // implied root maps to the destination. A single-file or
            // no-trailing-slash directory source has a NAMED top entry
            // ("a.txt"/"src"), so upstream emits the notice yet never counts the
            // destination root; the named entries are counted on their own.
            // Under `--relative` the root is the mkpath target, absent from the
            // flist, counted instead by `emit_relative_implied_parents`; a
            // `./`-anchored operand's "." is accounted for there too. Set the
            // notice flag either way; count the root only for a non-relative
            // copy-contents "." top entry (multiple sources keep their tally).
            if destination_root_created {
                let count_root = !context.sender_options().relative_paths_enabled()
                    && (multiple_sources
                        || plan
                            .sources()
                            .first()
                            .is_some_and(crate::local_copy::operands::SourceSpec::copy_contents));
                context
                    .summary_mut()
                    .mark_destination_root_created(count_root);
            }

            let destination_behaves_like_directory =
                destination_state.is_dir || plan.destination_spec().force_directory();

            // upstream: flist.c:3006-3067 - every operand is listed before the
            // first file is sent, so a directory replaced while an earlier
            // operand is copied is refused instead of being read as the new
            // one. A file operand pins its parent only under `--relative`, and
            // `--files-from` entries resolve from their own held base.
            if multiple_sources && !context.sender_options().files_from_enabled() {
                let relative = context.sender_options().relative_paths_enabled();
                let mut last = None;
                for operand in &operands {
                    let root = if operand.is_dir {
                        Some(operand.path.as_path())
                    } else {
                        operand.path.parent().filter(|_| relative)
                    };
                    if let Some(root) = root.filter(|_| root != last) {
                        context.remember_source_anchor(root);
                        last = Some(root);
                    }
                }
            }

            // upstream: flist.c:2827 send_file_list() folds every operand into
            // ONE flist before the generator's delete passes run, so no sweep
            // can remove an entry a sibling operand supplies. Reproduce that
            // shared-flist invariant for the live-walk engine by installing
            // the cross-source keep map before any operand is walked. With the
            // map ready, multi-source `--delete`/`--delete-during` sweeps run
            // at the upstream point in the walk instead of being downgraded to
            // a deferred pass (see `effective_delete_timing`). `--relative`
            // operand shapes carry implied parent directories the pre-scan
            // does not model; they keep the legacy deferred behaviour.
            if multiple_sources && !context.sender_options().relative_paths_enabled() {
                let overlap = build_cross_source_overlap(context, plan, destination_path);
                // Claimed up front, the destination is the directory's: the
                // walk skips a non-directory that lands on a claimed name.
                for destination in &overlap.directory_wins {
                    context.claim_destination(destination);
                }
                if context.options().delete_timing().is_some() {
                    context.set_cross_source_keep(overlap.keep);
                }
            }

            note_missing_operands(context, &operands);
            #[cfg(unix)]
            note_covered_operands(context, &operands);
            note_operand_read_errors(context, plan, &operands)?;

            // Build the ordered work list. Upstream accumulates every source into
            // ONE file list and sorts it globally (flist.c:3162
            // flist_sort_and_clean) before the generator itemizes it, so the
            // observable order is name-sorted, never command-line order. For a
            // multi-source copy-contents transfer that means the sources' contents
            // MERGE and sort together at the destination root
            // (`merged_contents_worklist`); for named operands it means the
            // operands themselves sort (`ordered_operands`). Both fall back to
            // command-line order for the shapes they do not cover.
            let worklist: Vec<SourceSpec> =
                match merged_contents_worklist(context, plan, destination_root_created)? {
                    Some(entries) => {
                        // The merged path bypasses the root recursive walk, so
                        // the root's delete sweep and the transfer root "."
                        // accounting (count + display row) are driven here.
                        // The sweep comes first: upstream prints a directory's
                        // `*deleting` rows ahead of its own row
                        // (generator.c:2362-2365 delete_in_dir runs while the
                        // directory entry itself is itemized).
                        if let Some(timing) = context.options().delete_timing() {
                            merged_root_delete_pass(context, destination_path, &entries, timing)?;
                        }
                        emit_merged_transfer_root(
                            context,
                            plan,
                            destination_path,
                            destination_root_created,
                        )?;
                        entries
                    }
                    None => operand_worklist(
                        plan,
                        &listed_sources,
                        context.sender_options().relative_paths_enabled(),
                    ),
                };

            #[cfg(unix)]
            note_delete_pass_dirs(context, &operands)?;

            let mut first_io_error: Option<LocalCopyError> = None;
            for source in &worklist {
                // upstream: the sender's file list, with every link_stat and
                // `skipping directory` notice, is complete before the receiver
                // fails to enter the destination; nothing listed is transferred.
                if entry_error.is_some() && listed_sources.contains(&source.key()) {
                    continue;
                }
                context.set_source_anchor(Some(source_confinement_anchor(source)));
                #[cfg(unix)]
                context.enter_start_dir(source);
                // Without the held base no entry can be resolved through the
                // ownership walk, so the operand fails rather than falling back
                // to the path-following open the walk exists to replace.
                if let Err(error) = context.set_files_from_base(source) {
                    logging::escape::eprint_terminal_fmt(format_args!("{error}"));
                    context.record_io_error();
                    first_io_error.get_or_insert(error);
                    continue;
                }
                let result = process_single_source(
                    context,
                    source,
                    destination_path,
                    destination_behaves_like_directory,
                    multiple_sources,
                    destination_root_created,
                )
                .map_err(|error| error.report_commit_failure(context.destination_root()));
                if let Err(error) = result {
                    if error.is_vanished_error() {
                        // upstream: flist.c:1751 - vanished files produce a warning
                        // and set IOERR_VANISHED, but transfer continues and no
                        // deletion is suppressed. A directory operand re-raising a
                        // vanish from inside its tree already reported it.
                        // full_fname() wraps the path in double quotes (util1.c:1650).
                        let error = if error.vanished_path() == Some(source.path()) {
                            logging::escape::eprint_terminal_fmt(format_args!(
                                "file has vanished: \"{}\"",
                                source.path().display()
                            ));
                            error.reported()
                        } else {
                            error
                        };
                        if first_io_error.is_none() {
                            first_io_error = Some(error);
                        }
                    } else if error.is_link_stat_failed() || error.is_change_dir_failed() {
                        // upstream: flist.c send_file_list() - a missing source
                        // argument prints `link_stat "%s" failed: %s` to stderr
                        // as a transfer error (exit 23), and the transfer
                        // continues with the remaining sources. Only an error
                        // other than ENOENT sets IOERR_GENERAL and with it stops
                        // the deletions (flist.c:3033-3037). log.c:666 /
                        // log.c:691 escape the name like any other line. A
                        // `skipping directory` notice of an earlier operand is
                        // still buffered and upstream has written it by now
                        // (flist.c:3062, log.c:691-695), so it goes out first.
                        logging::flush_buffered();
                        logging::escape::eprint_terminal_fmt(format_args!("{error}"));
                        if !error.is_missing_operand() {
                            context.record_io_error();
                        }
                        if first_io_error.is_none() {
                            first_io_error = Some(error);
                        }
                    } else if error.is_io_error() {
                        // upstream: rsync continues transferring remaining sources
                        // when individual entries fail with I/O errors, regardless
                        // of whether --delete is active. A walk-time failure was
                        // already recorded where the walk found it.
                        context.record_transfer_io_error();
                        if first_io_error.is_none() {
                            first_io_error = Some(error);
                        }
                    } else {
                        return Err(error);
                    }
                }
            }

            if let Some(error) = entry_error {
                return Err(error);
            }

            // Write the flist end-of-list marker, ID lists, the pre-30
            // io_error word, then delta data.
            // upstream: flist.c:3166-3170 - without INC_RECURSE, send_id_lists()
            // writes uid/gid name mappings after the flist end marker, and
            // protocol < 30 follows them with write_int(io_error).
            context.finalize_batch_flist()?;
            context.write_batch_id_lists()?;
            context.write_batch_flist_io_error()?;
            context.flush_batch_delta_to_batch()?;
            context.finish_wire_tally();
            // Stats are written by core::client::run::batch::finalize_batch()
            // after the engine returns, using actual transfer byte counts.

            // upstream: main.c:2163-2164 - `if (write_batch < 0) dry_run = 1`
            // forces dry_run when `--only-write-batch` is set, so the receiver
            // never reaches do_recv() / finish_transfer(). Mirror that by
            // returning before flushing deferred destination updates: in
            // OnlyWrite mode the batch file is the sole output and no
            // destination-side writes should be performed.
            //
            // The combination `DryRun + batch_writer present` distinguishes
            // `--only-write-batch` (this branch) from plain `--dry-run`
            // (no batch writer; falls through to the deferred-ops flush so
            // empty queues drain cleanly without side effects).
            if context.mode().is_dry_run() && context.options().get_batch_writer().is_some() {
                return Ok(completed_run_exit_error(context, first_io_error));
            }
            let late_io_error = flush_deferred_operations(context)?;
            Ok(completed_run_exit_error(
                context,
                first_io_error.or(late_io_error),
            ))
        })()
    };

    match result {
        Ok(exit_error) => {
            // upstream main.c:353,448: the transfer rate uses `endtime -
            // starttime`, the integer difference of two whole-second time_t
            // marks - not the sum of per-file copy durations (~0 for CoW) and
            // not a fractional clock. Capture the same whole-second span so a
            // transfer crossing a second boundary reports the upstream rate.
            let elapsed_secs = whole_unix_seconds().saturating_sub(run_start_secs);
            context
                .summary_mut()
                .record_wall_clock_elapsed(Duration::from_secs(elapsed_secs));
            let outcome = context.into_outcome();
            match exit_error {
                None => Ok(outcome),
                Some(error) => {
                    let (_summary, report) = outcome.into_summary_and_report();
                    Err(error.with_completed_report(report))
                }
            }
        }
        Err(error) => {
            context.rollback_on_error(&error);
            // upstream: log.c:545 rwrite() has already written the rows of
            // what was done when the signal ends the run.
            if matches!(error.kind(), LocalCopyErrorKind::Interrupted) {
                let (_summary, report) = context.into_outcome().into_summary_and_report();
                return Err(error.with_completed_report(report));
            }
            Err(error)
        }
    }
}

/// Refuses a `--relative` operand whose name would hold a `..`, before anything
/// is deleted, copied or created: upstream's sender exits while the receiver
/// still waits for the first file list. A `--files-from` line has lost its `..`
/// components by now.
///
/// upstream: flist.c:2986-2995, and flist.c:2899 for the lines.
fn refuse_parent_dir_operands(
    options: &LocalCopyOptions,
    plan: &LocalCopyPlan,
) -> Result<(), LocalCopyError> {
    if !options.relative_paths_enabled() || options.files_from_enabled() {
        return Ok(());
    }
    plan.sources()
        .iter()
        .find_map(|source| crate::operand::refused_relative_name(source.path().as_os_str()))
        .map_or(Ok(()), |name| {
            Err(LocalCopyError::parent_dir_in_relative_path(name))
        })
}

/// Whether the destination itself is entered, so that it is `.` from then on.
///
/// upstream: main.c:807-813 and :880-888 - a directory that exists or was made
/// is entered. A dry run only pretends to make it (`CD_SKIP_CHDIR`), and a lone
/// entry is written from the destination's parent (main.c:893-922).
const fn enters_root(state: &DestinationState, created: bool, mode: LocalCopyExecution) -> bool {
    state.is_dir && !(created && mode.is_dry_run())
}

/// Holds a failure to enter the destination for the end of the operand loop and
/// passes every other result through.
fn defer_entry_failure(
    result: Result<bool, LocalCopyError>,
    deferred: &mut Option<LocalCopyError>,
) -> Result<bool, LocalCopyError> {
    match result {
        Err(error) if error.is_destination_entry_failure() => {
            *deferred = Some(error);
            Ok(false)
        }
        other => other,
    }
}

/// Creates the destination directory the transfer needs and enters it.
///
/// upstream: main.c:789-804 - under `--mkpath`, make_path() builds the chain
/// and the re-stat enters it as an existing directory (`change_dir#1`,
/// main.c:809-813); otherwise do_mkdir() makes the one directory and
/// `change_dir#2` (main.c:871-893) enters it. A dry run creates nothing and
/// enters nothing (`CD_SKIP_CHDIR`).
fn create_destination_directory(
    destination: &Path,
    state: &mut DestinationState,
    mode: LocalCopyExecution,
    mkpath: bool,
) -> Result<bool, LocalCopyError> {
    let created = ensure_destination_directory(destination, state, mode, mkpath)?;
    if created && !mode.is_dry_run() {
        enter_destination(destination, created_destination_entry(mkpath))?;
    }
    Ok(created)
}

/// Enters the parent of a single-entry destination, which the file is then
/// written beneath under its own name.
///
/// upstream: main.c:897-922 get_local_name() - `change_dir#3` on the
/// destination's leading directories. A destination without a directory
/// component is written in the current directory and enters nothing. A dry
/// run whose `--mkpath` parent does not exist yet skips the chdir
/// (main.c:906-917); a real `--mkpath` run creates that parent later, while
/// the entry is transferred.
fn enter_single_entry_parent(
    context: &mut CopyContext,
    destination: &Path,
    mkpath: bool,
) -> Result<(), LocalCopyError> {
    let Some(parent) = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    if mkpath && !fs::metadata(parent).is_ok_and(|metadata| metadata.is_dir()) {
        // upstream: main.c:789-804 - make_path(dest, MKP_DROP_NAME) builds the
        // parent chain first; a parent that is not a directory fails its mkdir
        // there (EEXIST, util1.c:245-247). A dry run creates nothing and skips
        // the chdir (main.c:906-917).
        if context.mode().is_dry_run() {
            return Ok(());
        }
        make_single_entry_parent(destination, parent)?;
    }
    enter_destination(parent, DestinationEntry::Parent)?;
    context.record_entered_destination(parent);
    Ok(())
}

/// Decides the exit status a run owes once every entry has been processed.
///
/// Every flag consulted here marks an entry whose diagnostic was already
/// printed at its site; this only picks the code, the way upstream does after
/// the transfer has finished:
///
/// - `IOERR_GENERAL` / `got_xfer_error` (23): an entry dropped from the file
///   list (`flist.c:2093`, `flist.c:1755-1758`), an unsupported entry, a refused
///   `--remove-source-files` source (`sender.c:successful_send()`), a surviving
///   make-room obstacle (`delete.c:394-396`), a failed `atomic_create()`
///   (`generator.c:2972-2999`, `hlink.c:500`), a short source read
///   (`sender.c:887-893`), a swallowed delete error (`delete.c:373-376`), or
///   the first per-entry I/O error.
/// - `IOERR_VANISHED` (24): a source that disappeared mid-transfer.
/// - `IOERR_DEL_LIMIT` (25): deletions skipped by `--max-delete`, reported once
///   by `generator.c:3454-3457`.
///
/// upstream: `cleanup.c:229-237` applies DEL_LIMIT, then VANISHED, then
/// PARTIAL, so a later flag overrides an earlier one: 23 beats 24 beats 25.
fn completed_run_exit_error(
    context: &CopyContext,
    first_io_error: Option<LocalCopyError>,
) -> Option<LocalCopyError> {
    let skipped = context.skipped_deletes();
    if skipped > 0 {
        logging::escape::eprint_terminal_fmt(format_args!(
            "Deletions stopped due to --max-delete limit ({} skipped)",
            logging::comma_num(skipped)
        ));
    }
    let general = context.flist_io_error_occurred()
        || context.unsupported_operation_skipped()
        || context.sender_remove_error_occurred()
        || context.make_way_error_occurred()
        || context.xattr_reread_error_occurred()
        || context.create_error_occurred()
        || context.source_read_error_occurred()
        || context.io_error_requires_partial_exit();
    match first_io_error {
        Some(error) if !error.is_vanished_error() && error.is_reported() => {
            Some(LocalCopyError::partial_transfer())
        }
        Some(error) if !error.is_vanished_error() => Some(error),
        Some(_) if general => Some(LocalCopyError::partial_transfer()),
        Some(vanished) if vanished.is_reported() => Some(LocalCopyError::vanished_summary()),
        Some(vanished) => Some(vanished),
        None if general => Some(LocalCopyError::partial_transfer()),
        None if skipped > 0 => Some(LocalCopyError::delete_limit_exceeded(skipped)),
        None => None,
    }
}

/// The directory `path` is looked up in: its parent, `.` for a bare name, and
/// `path` itself for a root such as `/`.
fn operand_parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => path,
    }
}

/// The directory the sender would `chdir` into for `source`, used as the
/// confinement anchor for that operand's directory listings and content reads.
///
/// A trailing-slash operand (`src/`) transfers the directory's *contents*, so
/// the operand itself is the root; otherwise the operand is the first entry and
/// the directory it is looked up in is the root. For a bare name (`src`) that
/// is the working directory: without an anchor every directory below the
/// operand would be resolved by path, and one replaced by a symlink during the
/// run would be read wherever the link leads. Only the leaf of a path is safe
/// from that by itself.
///
/// upstream: `flist.c:2334-2404` `secure_opendir()` and
/// `flist.c:354-403` `open_sender_source_path()` resolve every listing and
/// every open beneath the operand, however it is spelled.
///
/// The marker alone does not make the operand a root: upstream's chdir lands
/// only when the name resolves to a DIRECTORY (`change_pathname()` ->
/// `change_dir()`). A marked operand that stats to a file, a symlink to a
/// file, or a dangling symlink keeps its `link_stat` result (`flist.c:540-544`
/// replaces the lstat only for a directory target) and is transferred as an
/// entry under its parent, so the parent is its anchor. The stat follows
/// symlinks because the chdir does.
fn source_confinement_anchor(source: &SourceSpec) -> PathBuf {
    let path = source.path();
    if source.copy_contents() && fs::metadata(path).is_ok_and(|meta| meta.is_dir()) {
        return path.to_path_buf();
    }
    operand_parent(path).to_path_buf()
}

/// Processes a single source entry in the copy operation.
fn process_single_source(
    context: &mut CopyContext,
    source: &SourceSpec,
    destination_path: &Path,
    destination_behaves_like_directory: bool,
    multiple_sources: bool,
    destination_root_created: bool,
) -> Result<(), LocalCopyError> {
    // Directory copy handlers set the correct offset before recursing.
    context.set_safety_depth_offset(0);
    context.enforce_timeout()?;

    // upstream: flist.c:2980-2985 - the operand's trailing DOTDIR marker is
    // stripped from the name that gets stat'd, opened and read; the marker
    // itself lives on in `name_type` (here `SourceSpec::copy_contents`). The
    // two must stay separate: the raw `operand/` form makes the kernel resolve
    // the trailing slash, which silently converts the lstat into a stat that
    // also demands a directory.
    let operand_path = operand_stat_path(context, source);
    let source_path = operand_path.as_ref();
    let metadata_start = Instant::now();

    let (relative_root, relative_parent) = compute_relative_paths(context, source);
    context.set_sender_names_rooted(relative_root.is_some() && source.relative_name_is_rooted());

    // upstream: flist.c:3718 flist_sort_and_clean() - after every source arg is
    // merged into one shared flist, an operand that duplicates a subtree already
    // contributed by an earlier `--relative` operand collapses away. The
    // streaming local-copy executor emits each operand's rows as it walks, so a
    // later operand whose SOURCE descends from (or equals) an earlier
    // recursively-walked operand's source directory would re-list the shared
    // subtree - its implied parents, itself, and its recursive contents. Skip it
    // here to reproduce the single-emission result. The covering key is the
    // source filesystem path, not the destination-relative root: two `--relative`
    // operands can carry the same relative suffix from different sources (e.g.
    // `-R down/3/deep extra/./down/3/deep/extra.added.value`), and upstream keeps
    // the distinct file because no earlier flist entry produced it - only a source
    // physically inside an already-walked directory is truly redundant. Guarded on
    // `--relative` (without it operands map to distinct basenames and never
    // overlap in the destination). A missing operand was in no walk: under
    // `--delete-missing-args` it still has its own entry to delete.
    if relative_root.is_some()
        && context.source_root_already_covered(source_path)
        && !context.is_missing_operand(&listed_name(context, relative_root.as_deref()))
    {
        return Ok(());
    }

    let metadata_result = fetch_source_metadata(
        context,
        source,
        source_path,
        destination_path,
        destination_behaves_like_directory,
        relative_root.as_deref(),
        metadata_start,
    )?;

    let metadata = match metadata_result {
        SourceMetadataResult::Found(m) => m,
        SourceMetadataResult::Handled => return Ok(()),
        SourceMetadataResult::NotFoundError(error) => {
            // upstream: flist.c send_file_list() - a source argument (operand or
            // --files-from entry) whose link_stat fails is reported as
            // `link_stat "%s" failed`, sets IOERR_GENERAL (exit 23,
            // RERR_PARTIAL), and the transfer continues with the remaining
            // sources. Distinct from a file that vanishes mid-transfer (exit
            // 24, "file has vanished").
            //
            // The name upstream prints is the operand anchored to the working
            // directory, not the operand as typed: `full_fname()` puts
            // `curr_dir` in front of every relative `fn` (util1.c:1663-1669).
            return Err(LocalCopyError::link_stat_failed(
                crate::local_copy::operand_diagnostic_name(source_path),
                error,
            ));
        }
        SourceMetadataResult::IoError(error) => {
            return Err(LocalCopyError::io(
                "access source",
                source_path.to_path_buf(),
                error,
            ));
        }
        SourceMetadataResult::ChangeDirFailed(dir, error) => {
            return Err(LocalCopyError::change_dir_failed(
                crate::local_copy::change_dir_diagnostic_name(&dir),
                error,
            ));
        }
    };

    context.record_file_list_generation(metadata_start.elapsed());

    // upstream: flist.c:334-338 - an operand listed as a directory that has
    // another identity by now is refused, whatever its name has become.
    #[cfg(unix)]
    if multiple_sources
        && !source.copy_contents()
        && let Some(error) = context
            .pinned_anchor_error(source_path)
            .filter(|error| error.raw_os_error() == Some(fast_io::errno::ELOOP))
    {
        logging::escape::eprint_terminal_fmt(format_args!(
            "rsync: [sender] opendir {} failed: {}",
            crate::local_copy::full_fname(source_path),
            crate::local_copy::upstream_io_error(&error)
        ));
        context.record_io_error();
        return Err(LocalCopyError::io("open directory", source_path, error));
    }
    #[cfg(not(unix))]
    let _ = multiple_sources;

    // upstream: flist.c:make_file() - skip files with bogus zero st_mode
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() == 0 {
            context.record_io_error();
            return Ok(());
        }
    }

    let file_type = metadata.file_type();

    let destination_base = if let Some(parent) = &relative_parent {
        destination_path.join(parent)
    } else {
        destination_path.to_path_buf()
    };

    let root_device = if context.sender_options().one_file_system_enabled() {
        device_identifier(source_path, &metadata)
    } else {
        None
    };

    let proc_ctx = SourceProcessingContext {
        source,
        source_path,
        metadata: metadata.clone(),
        file_type,
        relative_root: relative_root.clone(),
        destination_path,
        destination_base,
        destination_behaves_like_directory,
        root_device,
    };

    let record_relative = proc_ctx.compute_record_relative();

    // upstream: flist.c:2083-2097 send_file_name() - a named operand whose basename
    // cannot be strictly transcoded under --iconv is dropped from the file list
    // with a `cannot convert filename` diagnostic and io_error |= IOERR_GENERAL
    // (exit 23); it never reaches the transfer. The recursive walk gates a
    // directory's children in `planner`, but the planner never sees a top-level
    // operand's own leaf name (a single file, symlink, device, FIFO, or a
    // non-copy-contents directory), so gate it here at the one operand boundary.
    // A trailing-slash (`copy_contents`) directory contributes only its
    // children - its own name maps to the flist "." entry, which always
    // converts - so it is exempt and its children stay gated by the planner.
    if !source.copy_contents()
        && let Some(leaf) = source_path.file_name()
        && !name_is_convertible(leaf, context.options().iconv())
    {
        let display = record_relative
            .clone()
            .unwrap_or_else(|| PathBuf::from(Path::new(leaf)));
        emit_cannot_convert_filename(display.as_os_str());
        context.record_flist_io_error();
        return Ok(());
    }

    context.record_file_list_entry(record_relative.as_deref());

    // upstream: flist.c:3070-3085 - send_file_list() calls send_implied_dirs()
    // for each `--relative` operand *before* send_file_name() emits the operand
    // itself, so the implied parent directories precede the operand's row in the
    // itemize / verbose / stats stream. Surface those ancestor rows here, ahead
    // of the leaf's own record, mirroring that ordering.
    //
    // upstream: flist.c:3051-3054 - an excluded operand is skipped before
    // send_implied_dirs(), so it implies no parents.
    let operand_is_dotdir = file_type.is_dir() && source.copy_contents();
    let operand_excluded = relative_root
        .as_deref()
        .is_some_and(|relative| !context.allows(relative, file_type.is_dir()));
    if !crate::local_copy::excluded_operand_is_skipped(operand_is_dotdir, true, operand_excluded) {
        emit_relative_implied_parents(
            context,
            source,
            source_path,
            destination_path,
            relative_root.as_deref(),
            destination_root_created,
        )?;
    }

    // Record this operand's SOURCE path as a covering root once we know it is a
    // directory being walked recursively: its full subtree enters the flist
    // here, so a later `--relative` operand whose source equals or lies beneath
    // it is redundant (see `source_root_already_covered`). Non-recursive walks
    // (`-d`, or a single file) do not cover descendants, so they are not
    // registered. Keyed on the source path (not the relative root) so a distinct
    // source sharing the relative suffix is never wrongly skipped.
    if file_type.is_dir() && context.recursive_enabled() && relative_root.is_some() {
        context.register_expanded_source_root(source_path.to_path_buf());
    }

    if file_type.is_dir() {
        if source.copy_contents() {
            handle_directory_contents_copy(
                context,
                source_path,
                &metadata,
                relative_root.as_ref(),
                destination_path,
                root_device,
            )?;
        } else {
            handle_directory_copy(
                context,
                source_path,
                &metadata,
                relative_root.as_ref(),
                destination_path,
                &proc_ctx.destination_base,
                destination_behaves_like_directory,
                root_device,
            )?;
        }
    } else {
        handle_non_directory_source(context, &proc_ctx)?;
    }
    context.take_entry_attrs();

    retouch_relative_implied_dirs(
        context,
        source,
        source_path,
        destination_path,
        relative_root.as_deref(),
    )?;

    context.enforce_timeout()?;
    Ok(())
}

/// Surfaces the implied parent directories along a `--relative` source's path
/// as flist entries so the local-copy itemize (`-i`), `--stats` counters, and
/// verbose (`-v`) listing match upstream. Only the ancestors *above* the leaf
/// are recorded here; the leaf's own row is emitted by the file/directory
/// handler. The directories themselves are still physically materialized by
/// `prepare_parent_directory` during the leaf's copy - this pass records them.
///
/// upstream: flist.c:2532 `send_implied_dirs()` emits one `FLAG_IMPLIED_DIR`
/// entry per ancestor component (`flist.c:2587-2596`), bypassing the filter
/// chain (`flist.c:2545`) and deduplicating shared ancestors across operands;
/// the receiver then itemizes each as `cd+++++++++ <dir>/` and counts it under
/// the created-dir stats. `--no-implied-dirs` clears `implied_dirs`
/// (`flist.c:3081`), suppressing the whole set - mirrored by the guard below.
fn emit_relative_implied_parents(
    context: &mut CopyContext,
    source: &SourceSpec,
    source_path: &Path,
    destination_path: &Path,
    relative_root: Option<&Path>,
    destination_root_created: bool,
) -> Result<(), LocalCopyError> {
    if !context.sender_options().relative_paths_enabled() {
        return Ok(());
    }
    let Some(relative) = relative_root else {
        return Ok(());
    };

    // upstream: flist.c:2857-2858 - a protocol >= 30 sender (which a local transfer
    // always is, being a proto-32 sender/receiver pair) forces `implied_dirs = 1`
    // so the flagged implied parents are always placed in the shared flist and
    // counted toward "Number of files (dir: N)". `--no-implied-dirs` only tells
    // the receiver not to apply the source dir's attributes, which suppresses
    // the itemize row and the created-dir tally - not the flist entry itself.
    let implied_dirs = context.implied_dirs_enabled();

    let metadata_options = context.metadata_options();
    let omit_dir_times = context.omit_dir_times_enabled();
    let modify_window = context.options().modify_window();

    // Dot-dir transfer root ".": upstream flist.c:2950-2969+2929-2932 injects a
    // synthetic "." entry into the flist only when the operand's remainder after
    // its first `/./` begins with `./` (`implied_dot_dir`), so it counts toward
    // "Number of files" whenever directories are being transferred (the
    // `xfer_dirs` gate below). `src/./sub` reroots the relative path but adds no
    // "." entry. The entry is a real flist member, so it is both counted and
    // itemized like any other implied parent; the created-dir bump stays owned by
    // `mark_destination_root_created`, which is what distinguishes the freshly
    // made root from a pre-existing one.
    if let Some(anchor) = source.implied_dot_dir() {
        let dot = PathBuf::from(".");
        if context.mark_implied_dir_emitted(&dot) {
            // upstream: flist.c:3019 routes the synthetic "." through
            // send_file_name() -> make_file(), whose `if (S_ISDIR(st.st_mode))
            // { if (!xfer_dirs) { rprintf(FINFO, "skipping directory %s\n",
            // thisname); return NULL; } }` (flist.c:1770-1774) drops it when
            // directories are not being transferred. `thisname` is the
            // cleaned name passed in, so the text is exactly
            // `skipping directory .`. A NULL from make_file means no flist
            // entry at all: the "." is neither sized into the flist nor
            // counted under "Number of files (dir: N)".
            //
            // upstream: options.c:2774-2780 resolves `xfer_dirs` to
            // `recurse || -d || (list_only when neither was given)`;
            // options.c:2767-2768 forces it on for --files-from, which takes
            // the operand's own path and never reaches this branch.
            if context.xfer_dirs_enabled() {
                // upstream: flist.c:3006-3019 - the sender enters the anchor
                // and stats "." there, so a symlink to a directory is followed
                // and an anchor it cannot enter adds no entry.
                let anchor_meta = fs::metadata(anchor).ok();
                if let Some(meta) = &anchor_meta {
                    context.record_file_list_entry(non_empty_path(dot.as_path()));
                    context.summary_mut().record_directory_total();
                    capture_implied_parent(context, anchor, destination_path, &dot, meta)?;
                }

                // The leading-dot "." maps to the destination transfer root. When
                // that root is freshly created this run, upstream itemizes it
                // `cd+++++++++ ./` and counts it as a created dir (main.c:870-875);
                // a pre-existing root stays count-only (unchanged, suppressed under
                // -i). `--no-implied-dirs` (implied_dirs == false) drops both. In dry-run
                // the mkdir is elided, so "would create" is inferred from the root's
                // absence on disk. The itemize row snapshots the source anchor dir,
                // which exists in both modes (the destination may not yet).
                let root_created = destination_root_created
                    || (context.mode().is_dry_run() && !destination_path.exists());
                if implied_dirs
                    && let Some(meta) = &anchor_meta
                    && meta.file_type().is_dir()
                {
                    let snapshot = LocalCopyMetadata::from_metadata(meta, None);
                    let snapshot_len = snapshot.len();
                    let record = if root_created {
                        context.summary_mut().record_directory();
                        Some(
                            LocalCopyRecord::new(
                                dot.clone(),
                                LocalCopyAction::DirectoryCreated,
                                0,
                                Some(snapshot_len),
                                Duration::default(),
                                Some(snapshot),
                            )
                            .with_creation(true),
                        )
                    } else if let Ok(existing) =
                        destination_directory_metadata(context.entered_root(), destination_path)
                        && existing.file_type().is_dir()
                    {
                        open_listed_parent(
                            context,
                            destination_path,
                            meta,
                            &existing,
                            ParentVisit::First,
                        );
                        // Pre-existing transfer root: upstream still placed the
                        // synthetic "." in the flist, so the receiver reaches it
                        // like any other implied parent and itemizes it against
                        // the basis - an unchanged root is an all-dot `.d ./`
                        // row, surfaced under -ii and under --list-only and
                        // suppressed at -i. Same treatment the ancestor loop
                        // below gives `sub/`; only the leading "." was missing
                        // it, so the row vanished from both those cells while
                        // `--stats` (fed by record_file_list_entry above) still
                        // counted it.
                        let change_set = LocalCopyChangeSet::for_existing_directory(
                            meta,
                            &existing,
                            &metadata_options,
                            omit_dir_times,
                            false,
                            false,
                            modify_window,
                        );
                        Some(
                            LocalCopyRecord::new(
                                dot.clone(),
                                LocalCopyAction::MetadataReused,
                                0,
                                Some(snapshot_len),
                                Duration::default(),
                                Some(snapshot),
                            )
                            .with_change_set(change_set),
                        )
                    } else {
                        None
                    };
                    if let Some(record) = record {
                        context.record(record);
                    }
                }
            } else {
                context.record_skipped_directory(non_empty_path(dot.as_path()));
            }
        }
    }

    let components: Vec<&std::ffi::OsStr> = relative.iter().collect();
    let parent_count = components.len().saturating_sub(1);
    if parent_count == 0 {
        return Ok(());
    }

    let Some(source_root) = strip_path_suffix(source_path, relative) else {
        return Ok(());
    };
    let destination_root = strip_path_suffix(destination_path, relative)
        .unwrap_or_else(|| destination_path.to_path_buf());

    let mut accumulated = PathBuf::new();
    for component in &components[..parent_count] {
        accumulated.push(component);

        // Emit each ancestor once per transfer (upstream dedups via lastpath +
        // flist_sort_and_clean); a later operand sharing this prefix must not
        // re-list it.
        if !context.mark_implied_dir_emitted(&accumulated) {
            continue;
        }

        let source_dir = source_root.join(&accumulated);
        // upstream: flist.c:2583 - send_implied_dirs() sets `copy_links =
        // xfer_dirs = 1` around the ancestor loop, so the implied-parent stat
        // FOLLOWS symlinks: a symlinked ancestor is emitted as a real directory
        // (its `-i` itemize row and `--stats` dir count), matching the two
        // protocol paths (generator/file_list/mod.rs:326,491). symlink_metadata
        // reports a symlinked ancestor as a non-directory and drops it, losing
        // the itemize row and the dir count. Best-effort: an ancestor that
        // vanished or is not a directory is skipped silently.
        let source_meta = match fs::metadata(&source_dir) {
            Ok(meta) if meta.file_type().is_dir() => meta,
            _ => continue,
        };
        let destination_dir = destination_root.join(&accumulated);
        let existing_meta = if context.entry_parent_pending(&destination_dir) {
            None
        } else {
            fast_io::destination_at::entry_metadata(&destination_dir)
                .ok()
                .filter(|meta| meta.file_type().is_dir())
        };

        let relative_path = accumulated.clone();

        // upstream: flist.c:2857-2858 - implied dirs always join the shared flist, so
        // each counts toward "Number of files (dir: N)" even under
        // --no-implied-dirs.
        context.record_file_list_entry(non_empty_path(relative_path.as_path()));
        context.summary_mut().record_directory_total();
        capture_implied_parent(
            context,
            &source_dir,
            &destination_dir,
            &relative_path,
            &source_meta,
        )?;

        // --no-implied-dirs (implied_dirs == false): the receiver applies no source
        // attributes, so there is no itemize/verbose row and no created-dir
        // bump - the flist count above is the only observable effect.
        if !implied_dirs {
            continue;
        }
        if let Some(existing) = existing_meta.as_ref() {
            open_listed_parent(
                context,
                &destination_dir,
                &source_meta,
                existing,
                ParentVisit::First,
            );
        }

        let snapshot = LocalCopyMetadata::from_metadata(&source_meta, None);
        let snapshot_len = snapshot.len();

        let record = if let Some(existing) = existing_meta.as_ref() {
            // Pre-existing ancestor: no ITEM_IS_NEW; itemize against the basis so
            // an unchanged dir stays an all-dot `.d` row (shown only under -vv).
            let change_set = LocalCopyChangeSet::for_existing_directory(
                &source_meta,
                existing,
                &metadata_options,
                omit_dir_times,
                false,
                false,
                modify_window,
            );
            LocalCopyRecord::new(
                relative_path,
                LocalCopyAction::MetadataReused,
                0,
                Some(snapshot_len),
                Duration::default(),
                Some(snapshot),
            )
            .with_change_set(change_set)
        } else {
            context.summary_mut().record_directory();
            LocalCopyRecord::new(
                relative_path,
                LocalCopyAction::DirectoryCreated,
                0,
                Some(snapshot_len),
                Duration::default(),
                Some(snapshot),
            )
            .with_creation(true)
        };
        context.record(record);
    }

    Ok(())
}

/// Retouches the implied parent directories materialized along this source's
/// `--relative` chain so they carry the source's directory metadata rather
/// than the wall-clock timestamps deposited by `create_dir_all` and the FS
/// side-effect of writing children.
///
/// Mirrors upstream rsync's two-phase approach:
///
/// 1. `flist.c:3017-3019` + `flist.c:2532` (`send_implied_dirs`) emit each
///    implied parent (and the leading `.` when the operand carries the dot
///    marker) into the flist with `FLAG_IMPLIED_DIR`.
/// 2. `generator.c:2331` (`set_file_attrs` during `recv_generator`) and
///    `generator.c:3055-3108` (`touch_up_dirs` at end-of-transfer) make sure
///    every implied dir ends the transfer with the source's mtime/perms even
///    after the receiver wrote children into it.
///
/// We replay both stages in a single post-source pass so file children added
/// via a sibling source cannot leave the parent dir's mtime stuck at the
/// wall-clock value the FS assigned during the file write.
fn retouch_relative_implied_dirs(
    context: &mut CopyContext,
    source: &SourceSpec,
    source_path: &Path,
    destination_path: &Path,
    relative_root: Option<&Path>,
) -> Result<(), LocalCopyError> {
    if context.mode().is_dry_run()
        || !context.sender_options().relative_paths_enabled()
        || !context.implied_dirs_enabled()
    {
        return Ok(());
    }

    let metadata_options = if context.omit_dir_times_enabled() {
        context.metadata_options().preserve_times(false)
    } else {
        context.metadata_options()
    };

    // Phase 1: stamp the destination operand from the anchor only when upstream
    // sends the synthetic transfer-root "." (flist.c:2950-2969+2929-2932).
    // `src/./f` re-roots the relative path without that entry, so the
    // destination root keeps its own attributes.
    context.check_shutdown()?;
    if let Some(anchor) = source.implied_dot_dir() {
        stamp_directory_from_source(context, destination_path, anchor, &metadata_options)?;
    }

    // Phase 2: walk every implied parent dir along the relative chain and
    // stamp each one from its source counterpart. For directory sources we
    // skip the leaf because copy_directory_recursive's own
    // apply_final_directory_metadata stamps it; for file/symlink/special
    // sources every component of the relative path IS an implied parent.
    let Some(relative) = relative_root else {
        return Ok(());
    };
    let components: Vec<&std::ffi::OsStr> = relative.iter().collect();
    if components.is_empty() {
        return Ok(());
    }
    let parent_count = components.len().saturating_sub(1);
    if parent_count == 0 {
        return Ok(());
    }

    let Some(source_root) = strip_path_suffix(source_path, relative) else {
        return Ok(());
    };
    let destination_root = strip_path_suffix(destination_path, relative)
        .unwrap_or_else(|| destination_path.to_path_buf());

    let mut accumulated = PathBuf::new();
    for component in &components[..parent_count] {
        context.check_shutdown()?;
        accumulated.push(component);
        let src_dir = source_root.join(&accumulated);
        let dst_dir = destination_root.join(&accumulated);
        stamp_directory_from_source(context, &dst_dir, &src_dir, &metadata_options)?;
    }

    Ok(())
}

/// Applies `source_dir`'s directory metadata to `dest_dir`, following a symlink
/// at `source_dir` as the sender does (upstream: flist.c:2583), silently skipping
/// the pair when either side is not a directory we can stat. Mirrors the
/// best-effort stance of upstream `set_file_attrs` for implied dirs - the
/// transfer is allowed to proceed even when an implied parent is unstable
/// (vanished or replaced with a non-dir between phases). The directory stays open
/// to its owner for the sources that follow.
fn stamp_directory_from_source(
    context: &mut CopyContext,
    dest_dir: &Path,
    source_dir: &Path,
    metadata_options: &::metadata::MetadataOptions,
) -> Result<(), LocalCopyError> {
    let source_meta = match fs::metadata(source_dir) {
        Ok(meta) if meta.file_type().is_dir() => meta,
        _ => return Ok(()),
    };
    let dest_meta = match destination_directory_metadata(context.entered_root(), dest_dir) {
        Ok(meta) if meta.file_type().is_dir() => meta,
        _ => return Ok(()),
    };
    // The implied parent already exists on disk here, so its current stat is
    // the `dest_mode()` exists input: a `--chmod` without `--perms` keeps
    // its bits rather than rewriting them.
    ::metadata::apply_directory_metadata_with_options(
        dest_dir,
        &source_meta,
        metadata_options.clone(),
        Some(&dest_meta),
    )
    .map_err(crate::local_copy::map_metadata_error)?;
    open_listed_parent(
        context,
        dest_dir,
        &source_meta,
        &dest_meta,
        ParentVisit::Applied,
    );
    Ok(())
}

/// Strips `relative` from the trailing components of `path`. Returns the
/// remaining prefix. Used to recover the source/destination roots used to
/// join an implied-dir chain back together for stamping.
fn strip_path_suffix(path: &Path, relative: &Path) -> Option<PathBuf> {
    let path_components: Vec<_> = path.components().collect();
    let rel_components: Vec<_> = relative.components().collect();
    if rel_components.len() > path_components.len() {
        return None;
    }
    let split = path_components.len() - rel_components.len();
    for (idx, rel) in rel_components.iter().enumerate() {
        if path_components[split + idx].as_os_str() != rel.as_os_str() {
            return None;
        }
    }
    let mut root = PathBuf::new();
    for component in &path_components[..split] {
        root.push(component.as_os_str());
    }
    if root.as_os_str().is_empty() {
        return Some(PathBuf::from("."));
    }
    Some(root)
}

/// Flushes all deferred operations after source processing is complete.
/// Returns the first error of a delayed update or link.
fn flush_deferred_operations(
    context: &mut CopyContext,
) -> Result<Option<LocalCopyError>, LocalCopyError> {
    let late_io_error = context.flush_deferred_updates()?;
    context.flush_deferred_symlinks()?;
    context.flush_deferred_deletions()?;
    context.flush_deferred_syncs()?;
    // Final directory-mtime touch-up. Runs once, after every late in-directory
    // mutation above (delayed-update renames, deletions, backups) has bumped
    // the destination directory mtimes that apply_final_directory_metadata set.
    // upstream: generator.c:3473-3475 touch_up_dirs after handle_delayed_updates.
    context.touch_up_dirs()?;
    context.enforce_timeout()?;
    Ok(late_io_error)
}

/// Deletes a destination entry whose source has gone missing.
///
/// Invoked when `--delete-missing-args` is active and the source path
/// no longer exists on disk.
pub(super) fn delete_missing_source_entry(
    context: &mut CopyContext,
    source: &SourceSpec,
    destination_path: &Path,
    destination_behaves_like_directory: bool,
    relative_root: Option<&Path>,
) -> Result<(), LocalCopyError> {
    // upstream: flist.c:2980-3023 - without --relative a trailing-slash operand
    // is entered with change_dir(), whose failure is the error; under
    // --relative the whole name is stat'ed, so a missing one is a missing arg
    // like any other.
    if source.copy_contents() && relative_root.is_none() {
        return Ok(());
    }

    let source_path = source.path();
    let relative = if let Some(root) = relative_root {
        root.to_path_buf()
    } else {
        let name = source_path.file_name().ok_or_else(|| {
            LocalCopyError::invalid_argument(LocalCopyArgumentError::FileNameUnavailable)
        })?;
        PathBuf::from(Path::new(name))
    };

    // upstream: flist.c:3044-3048 - the sender still lists the missing operand
    // as a mode-0 entry, and its `IS_SPECIAL` test (flist.c:766) is false for
    // mode 0, so a local copy counts it in the `reg` remainder of "Number of
    // files". Only a receiver's final `else` (flist.c:3351-3352) makes it a
    // special, and in a local copy the client is the sender.
    context.record_file_list_entry(non_empty_path(relative.as_path()));
    context.summary_mut().record_regular_file_total();

    let target = if destination_behaves_like_directory {
        destination_path.join(&relative)
    } else {
        destination_path.to_path_buf()
    };

    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(LocalCopyError::io(
                "inspect destination entry",
                target.clone(),
                error,
            ));
        }
    };

    let file_type = metadata.file_type();

    if !context.allows_deletion(relative.as_path(), file_type.is_dir()) {
        return Ok(());
    }

    // upstream: generator.c:2157-2164 - the missing operand reaches
    // `delete_item(fname, mode, del_opts)`, and `del_opts` carries
    // `DEL_RECURSE` only for `delete_mode || force_delete` (generator.c:1995).
    // Without it a populated directory is kept, even under `--dry-run`.
    let recurse = context.force_replacements_enabled() || context.options().delete_extraneous();
    if file_type.is_dir()
        && refuse_populated_directory(context, &target, Some(relative.as_path()), recurse)?
    {
        return Ok(());
    }

    // upstream: delete.c:276-375 - from here on it is delete_item(): the
    // contents first when the directory may be emptied, the cap leaf by leaf,
    // one itemized row per removal, and nothing removed under --dry-run.
    delete_named_entry(context, &target, &relative)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_name_is_anchored_at_the_working_directory() {
        let anchor = |operand: &str| {
            let source = SourceSpec::from_operand(&OsString::from(operand), false).expect("source");
            source_confinement_anchor(&source)
        };
        for (operand, expected) in [
            ("c", "."),
            ("./c", "."),
            ("p/c", "p"),
            ("/c", "/"),
            ("/", "/"),
            ("..", ".."),
        ] {
            assert_eq!(anchor(operand), Path::new(expected), "{operand}");
        }
        // `/` as an operand is a directory's contents and never gets here.
        assert_eq!(operand_parent(Path::new("/")), Path::new("/"));
    }

    /// The paths of [`operand_worklist`] for `operands` (the last one is the
    /// destination) when `listed` are the operands that reach the file list.
    fn worklist(operands: &[&str], listed: &[&str]) -> Vec<PathBuf> {
        let operands: Vec<OsString> = operands.iter().copied().map(OsString::from).collect();
        let plan = LocalCopyPlan::from_operands(&operands).expect("plan builds");
        let listed: Vec<SourceSpec> = listed
            .iter()
            .map(|operand| {
                SourceSpec::from_operand(&OsString::from(operand), false).expect("operand parses")
            })
            .collect();
        let listed = listed.iter().map(SourceSpec::key).collect();
        operand_worklist(&plan, &listed, false)
            .iter()
            .map(|source| source.path().to_path_buf())
            .collect()
    }

    /// upstream: flist.c:3030-3039 - `send_file_list()` reports a failed
    /// `link_stat()` as it reaches the operand, so `zz b aa a zz` prints `zz`,
    /// `aa`, `zz`: command-line order, not the sorted order of the file list
    /// (flist.c:3162), and a repeated operand once per occurrence.
    #[test]
    fn unlisted_operands_run_first_in_command_line_order_once_per_occurrence() {
        assert_eq!(
            worklist(
                &[
                    "zz_missing",
                    "listed_b",
                    "aa_missing",
                    "listed_a",
                    "zz_missing",
                    "dst"
                ],
                &["listed_b", "listed_a"],
            ),
            [
                "zz_missing",
                "aa_missing",
                "zz_missing",
                "listed_a",
                "listed_b"
            ]
            .map(PathBuf::from)
        );
    }

    /// A destination that exists or was made is entered. A dry run only
    /// pretends to make it, and a lone entry takes its name instead.
    #[test]
    fn only_a_real_directory_is_entered() {
        use LocalCopyExecution::{Apply, DryRun};
        for (is_dir, created, mode, entered) in [
            (true, false, Apply, true),
            (true, false, DryRun, true),
            (true, true, Apply, true),
            (true, true, DryRun, false),
            (false, false, Apply, false),
        ] {
            let state = DestinationState {
                is_dir,
                ..DestinationState::default()
            };
            let case = (is_dir, created, mode);
            assert_eq!(enters_root(&state, created, mode), entered, "{case:?}");
        }
    }

    /// A listed operand keeps upstream's duplicate removal: it is transferred
    /// once however often it was given (flist.c:3162 flist_sort_and_clean).
    #[test]
    fn a_repeated_listed_operand_is_worked_once() {
        assert_eq!(
            worklist(&["listed", "missing", "listed", "dst"], &["listed"]),
            ["missing", "listed"].map(PathBuf::from)
        );
    }

    /// `l` can be listed when `l/` is not: a dangling symlink is copied as a
    /// link, and its contents are an error, which upstream reports before it
    /// transfers anything (flist.c:3030-3039).
    #[test]
    fn an_unlisted_contents_operand_runs_ahead_of_the_listed_one() {
        assert_eq!(
            worklist(&["l", "z", "l/", "dst"], &["l", "z"]),
            ["l", "l", "z"].map(PathBuf::from)
        );
        assert_eq!(
            worklist(&["z", "l", "l/", "dst"], &["z", "l/"]),
            ["l", "z", "l"].map(PathBuf::from)
        );
    }
}
