//! File list building, walking, and sorting for the generator role.
//!
//! Implements filesystem scanning (`walk_path`), `FileEntry` construction
//! (`create_entry`), hardlink index assignment, UID/GID collection, and
//! INC_RECURSE partitioning into per-directory segments.
//!
//! # Submodules
//!
//! - `batch_stat` - Parallel metadata resolution for directory children
//! - `walk` - Recursive directory traversal and symlink resolution
//! - `entry` - `FileEntry` construction from filesystem metadata
//! - `hardlinks` - Hardlink index assignment and UID/GID collection
//! - `inc_recurse` - INC_RECURSE file list partitioning
//!
//! # Upstream Reference
//!
//! - `flist.c:2739` - `send_file_list()` main file list builder
//! - `flist.c:1681` - `send_file_entry()` per-file encoding
//! - `hlink.c:match_hard_links()` - post-sort hardlink index assignment

mod batch_stat;
mod entry;
mod flist_checksums;
mod hardlinks;
mod iconv;
mod inc_recurse;
mod walk;

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use fast_io::EntryMetadata;

use logging::PhaseTimer;
use protocol::flist::FileEntry;

use super::GeneratorContext;

#[cfg(all(unix, test))]
pub(super) use self::entry::rdev_to_major_minor;

/// Marks a directory entry as an implied parent directory on the wire.
///
/// upstream: flist.c:2467 - `send_implied_dirs()` sets each implied parent's
/// flags to `(flags | FLAG_IMPLIED_DIR) & ~(FLAG_TOP_DIR | FLAG_CONTENT_DIR)`,
/// clearing CONTENT_DIR so the receiver does NOT scan the dir for `--delete`.
/// upstream: flist.c:2670 - the `--files-from`/`--relative` transfer-root `.`
/// is sent the same way (`& ~FLAG_CONTENT_DIR`). At encode time (flist.c:735)
/// a dir with FLAG_IMPLIED_DIR and no FLAG_CONTENT_DIR serializes as
/// `XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR`, which the receiver decodes back to
/// FLAG_IMPLIED_DIR (flist.c:1481-1484) - never FLAG_CONTENT_DIR. In oc's flat
/// encoding that wire pair is `top_dir = true` + `content_dir = false`
/// (write/xflags.rs:93,284). A real content dir keeps `content_dir = true`.
///
/// Marking implied parents as content dirs (the old default) makes a real
/// upstream receiver scan them for `--delete` and over-delete stale files
/// upstream preserves (data loss).
fn mark_implied_dir(entry: &mut FileEntry) {
    entry.set_top_dir(true);
    entry.set_content_dir(false);
}

impl GeneratorContext {
    /// Builds the file list from the specified paths.
    ///
    /// This walks the filesystem starting from each path in the arguments
    /// and builds a sorted file list for transmission.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2739` - `send_file_list()` - Main file list builder
    /// - `flist.c:1681` - `send_file_entry()` - Per-file encoding
    ///
    /// Mirrors upstream recursive directory scanning and file list construction behavior.
    pub fn build_file_list(&mut self, base_paths: &[PathBuf]) -> io::Result<usize> {
        // upstream: stats.flist_buildtime
        self.timing.flist_build_start = Some(Instant::now());

        self.clear_file_list();

        // Decide up front whether the lazy on-demand producer will build
        // this transfer. When it does, the top-level walk below scans only ONE
        // level (subdirectories are emitted but not descended, upstream
        // FLAG_DIVERT_DIRS); each subdirectory is scanned on demand from the
        // transfer loop. The flag is read by `walk_path_with_metadata` (scope
        // selection) and the partition seam (tree seeding). When ineligible it
        // stays `false` and the walk fully recurses exactly as before.
        self.lazy_producer_active = self.lazy_producer_eligible(base_paths.len());

        // upstream: flist.c:2439 - pre-allocate FLIST_START pointer slots
        const FLIST_START: usize = 4096;
        self.file_list.reserve(FLIST_START);
        self.source_bases.reserve(FLIST_START);

        let relative_paths = self.config.flags.relative;
        // upstream: clientserver.c:1063 - `change_dir(module_chdir, CD_NORMAL)`
        // puts a daemon server's `curr_dir` at the module root before a single
        // positional is read, and `glob_expand_module()` (util1.c:884) plus
        // `sanitize_path(NULL, argv[i], "", 0, ..)` (options.c:2414) hand the
        // sender module-RELATIVE positionals. oc-rsync never `chdir()`s and
        // resolves each positional to an absolute on-disk path instead, so the
        // module root is the base `--relative` must name against. Without it the
        // walk base is `/` and the daemon's real filesystem prefix goes out on
        // the wire as the transmitted name.
        let daemon_module_root = self
            .config
            .connection
            .served_module_root()
            .map(Path::to_path_buf);
        // upstream: flist.c:send_implied_dirs() - every parent directory of a
        // --relative source must be present in the file list so the receiver
        // can find it via flist_find_name() (generator.c:1702). We track
        // emitted ancestors across sources to avoid duplicate entries.
        let mut implied_ancestors: HashSet<PathBuf> = HashSet::new();
        // upstream: flist.c:2891 - a positional operand whose transmitted name
        // begins with a bare `./` sets `implied_dot_dir`, which fires the
        // synthetic `.` transfer-root emission below (once per build).
        let mut implied_dot_dir = false;
        for base_path in base_paths {
            // upstream: flist.c:2925-2932 - a non-relative DOTDIR operand's
            // `dir` half is entered before anything is stat'd, so a failure
            // here preempts `link_stat` and the `--missing-args` handling.
            if !relative_paths
                && let Some((dir, error)) =
                    engine::local_copy::operand_change_dir_failure(base_path)
            {
                self.report_change_dir_failure(&dir, &error);
                continue;
            }
            // upstream: flist.c:2861-2872 - non-relative mode splits each
            // positional on the LAST `/`: `dir = strrchr(fbuf, '/')` becomes
            // the parent and `fn` becomes the basename, then `chdir(dir)`
            // walks `fn`. This makes the wire-side relative names carry the
            // source basename (e.g. `foo` and `foo/one` for source
            // `<mod>/foo`) instead of the post-strip-prefix names (which
            // would be empty for the source dir and `one` for its child,
            // mismatching upstream's wire output and tripping the
            // receiver's `rejecting unrequested file-list name` check).
            // upstream: flist.c:2874 - --relative additionally honours the
            // `/./` anchor and emits implied parent directories.
            let (base, path) = if relative_paths {
                self.rooted_names =
                    relative_name_is_rooted(base_path, daemon_module_root.as_deref());
                relative_walk_base(base_path, daemon_module_root.as_deref())
            } else {
                non_relative_walk_base(base_path)
            };
            // upstream: flist.c:2840-2908 - `name_type` is a SEPARATE local
            // from `fbuf`. It is decided from the operand as typed and then
            // survives the normalisation that strips the marker out of the
            // transmitted name, which is why the follow at flist.c:2937 still
            // fires for a `--relative` operand whose name is now marker-free.
            // Read it from the raw operand for exactly that reason.
            //
            // The trailing-`..` DOTDIR spelling (flist.c:2835-2842) is
            // deliberately NOT folded in here. `name_type` feeds exactly one
            // thing, `resolve_symlink_metadata`'s follow disjunct, and that
            // disjunct only fires when the operand itself lstat()s as a
            // symlink. `lstat("X/..")` never can: `..` is resolved by the
            // kernel, so the result is a directory or an error (MEASURED:
            // real dir, symlinked dir, dangling symlink, and `/` all confirm
            // it). Adding the disjunct there was inert - a mutation that
            // reverted it killed no test - so it is left out rather than
            // carried as a second, unexercised spelling of the same rule.
            // `non_relative_walk_base` is where the spelling does its work.
            let name_type = NameType::from_operand(base_path);
            // upstream: flist.c:2939-2943 - the first operand whose relative
            // name begins with a bare `./` sends the synthetic `.` once its
            // containing directory is entered, ahead of the operand's own
            // link_stat. It is dropped when directories are not transferred
            // (send_file1(), flist.c:2931 "skipping directory .").
            if relative_paths && !implied_dot_dir && operand_sets_implied_dot(base_path) {
                implied_dot_dir = true;
                self.emit_implied_dot_dir()?;
            }
            let operand_start = self.file_list.len();
            // upstream: flist.c:2502-2522 - pre-stat each top-level source and
            // apply missing_args handling. Separates "source never existed" from
            // "source vanished during recursive walk".
            if !self.try_walk_source_entry(&base, &path, name_type)? {
                continue;
            }
            let walked = self.file_list.len() - operand_start;
            // upstream: flist.c:2780 - `if (relative_paths &&
            // protocol_version >= 30) implied_dirs = 1;` forces the sender to
            // emit flagged implied parent dirs at protocol >= 30 regardless of
            // --no-implied-dirs. At protocol < 30 the flag is honoured
            // (flist.c:2983 `else if (implied_dirs && ...)`), so
            // --no-implied-dirs omits the implied parents from the flist and the
            // receiver recreates them via make_path (generator.c:1718) without
            // their source metadata. Mirror both: emit when implied dirs are on
            // OR the protocol forces them.
            //
            // upstream: flist.c:2983-2998 - send_implied_dirs() runs before the
            // operand's send_file_name(), so the parents go out first. The
            // operand is stat'd before them, which is why they are emitted after
            // the walk and rotated ahead of its entries.
            if relative_paths && (!self.config.flags.no_implied_dirs || self.protocol.as_u8() >= 30)
            {
                self.emit_implied_parents(&base, &path, &mut implied_ancestors)?;
                self.move_tail_ahead_of(operand_start, walked);
            }
        }
        self.rooted_names = false;

        // upstream: flist.c:1843-1867 send_file1() - drop entries whose names
        // cannot be strictly transcoded under --iconv before ndx assignment and
        // INC_RECURSE segmentation, so sender/receiver ndx values stay aligned.
        self.drop_unconvertible_entries();

        self.sort_and_clean_file_list();

        // upstream: flist.c:828-835 - numbered in send order. Under INC_RECURSE
        // the send order only exists once the list is partitioned, so
        // `reorder_and_build_segments` numbers it instead.
        #[cfg(any(unix, windows))]
        if self.config.flags.hard_links && !self.inc_recurse() {
            self.assign_hardlink_indices();
        }

        self.timing.flist_build_end = Some(Instant::now());
        self.collect_id_mappings()?;

        Ok(self.file_list.len())
    }

    /// Builds a file list from `--files-from` entries.
    ///
    /// Unlike [`build_file_list`](Self::build_file_list), which treats each
    /// positional argument as its own base for `walk_path`, this method honors
    /// the per-entry base produced by
    /// `split_files_from_entry`.
    /// Each entry's wire-side relative name is computed by stripping its own
    /// `base`, matching upstream rsync's `chdir(dir)` + transmit-`fn` split
    /// (`flist.c:2863-2876`). The `base_dir` argument is the source argument
    /// shared by entries without a `/./` anchor and, in `--relative` mode with
    /// a leading `./` anchor, roots the implied transfer-root `.` entry.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2754-2779` - `change_dir(argv[0])` then read relative filenames
    /// - `flist.c:2863-2876` - per-entry `/./` anchor split
    /// - `flist.c:2848-2899` - `implied_dot_dir` gates the transfer-root `.`
    ///   emission via `send_file_name(".", ..., FLAG_IMPLIED_DIR & ~FLAG_CONTENT_DIR, ...)`
    pub fn build_file_list_with_base(
        &mut self,
        base_dir: &Path,
        entries: &[super::filters::FilesFromEntry],
    ) -> io::Result<usize> {
        self.timing.flist_build_start = Some(Instant::now());

        self.clear_file_list();
        #[cfg(unix)]
        self.hold_files_from_base(base_dir)?;

        // --files-from always uses the eager whole-tree build; the lazy producer
        // covers only single-source `-r` transfers.
        self.lazy_producer_active = false;

        const FLIST_START: usize = 4096;
        self.file_list.reserve(FLIST_START);
        self.source_bases.reserve(FLIST_START);

        // upstream: flist.c:2619-2670 - the transfer-root `.` entry is emitted
        // ONLY in `--relative` mode and ONLY when some `--files-from` entry has
        // a leading `./` anchor (`implied_dot_dir`). Upstream emits it via
        // `send_file_name(".", ..., (flags | FLAG_IMPLIED_DIR) & ~FLAG_CONTENT_DIR, ...)`
        // (flist.c:2659): FLAG_IMPLIED_DIR set, FLAG_TOP_DIR NOT set,
        // FLAG_CONTENT_DIR cleared. Such an entry does NOT scope `--delete` over
        // the destination root. A plain list with no `./` anchor emits NO `.`
        // entry at all.
        //
        // Emitting an unconditional `.` here (the old behaviour) produced a
        // spurious `.d ./` itemize row on the receiver and, worse, with
        // `--delete` its TOP_DIR + CONTENT_DIR flags scoped deletion over the
        // destination root, deleting stale root-level files that upstream
        // preserves (data loss).
        //
        // Wire encoding: FLAG_IMPLIED_DIR with FLAG_CONTENT_DIR cleared
        // serializes as XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR (flist.c:735-737);
        // the receiver decodes that pair back to FLAG_IMPLIED_DIR
        // (flist.c:1481-1484), never FLAG_TOP_DIR/FLAG_CONTENT_DIR. In oc's flat
        // encoding that is `set_top_dir(true)` + `set_content_dir(false)`
        // (`calculate_basic_flags`/`calculate_directory_flags`).
        //
        // A leading-`./` entry never has `path == base` (a bare `.`/`./` DOTDIR
        // does, but carries `implied_dot == false`), so the two never collide
        // on a duplicate root `.`.
        //
        // upstream: flist.c:2927-2942 - the `.` is sent once the line's
        // directory part has been entered, so it carries that directory's
        // attributes, and a line whose directory cannot be entered resets
        // `implied_dot_dir` for the next one (flist.c:2933-2938).
        let (dir_failures, entered_dirs) = self.enter_files_from_dirs(base_dir, entries);
        let implied_root = entries
            .iter()
            .enumerate()
            .find(|(index, entry)| entry.implied_dot && !dir_failures.contains_key(index));
        if self.config.flags.relative
            && let Some((index, entry)) = implied_root
            && let Ok(meta) = entered_dirs.get(&index).map_or_else(
                || std::fs::symlink_metadata(base_dir).map(EntryMetadata::from),
                |meta| Ok(meta.clone()),
            )
            && meta.is_dir()
        {
            // upstream: flist.c:3007 - the implied dot dir is sent with
            // NO_FILTERS (0).
            let mut dot_entry = self.create_entry(&entry.base, PathBuf::from("."), &meta, 0)?;
            mark_implied_dir(&mut dot_entry);
            self.push_file_item(dot_entry, entry.base.clone());
        }

        // Every --files-from entry that is itself a directory. Used only to
        // derive `implied_only_dirs` below, which suppresses the top-level walk
        // for ancestors that are NOT also explicit entries. Keys are the
        // (base, wire-relative) pair so two entries that resolve to the same
        // filesystem path but through different `/./` anchors do not collide.
        let send_implied_dirs = self.config.flags.relative
            && (!self.config.flags.no_implied_dirs || self.protocol.as_u8() >= 30);
        let mut explicit_dirs: HashSet<(PathBuf, PathBuf)> = HashSet::new();
        // upstream: flist.c:2969-2972 - an excluded entry is skipped before
        // send_implied_dirs(), so it implies no parents. Decided here, on the
        // stat this loop already makes.
        let mut implies_no_parents = vec![false; entries.len()];
        for (index, (entry, skipped)) in entries
            .iter()
            .zip(implies_no_parents.iter_mut())
            .enumerate()
        {
            if dir_failures.contains_key(&index) {
                continue;
            }
            if let Ok(rel) = entry.path.strip_prefix(&entry.base)
                && !rel.as_os_str().is_empty()
                && let Ok(meta) = std::fs::symlink_metadata(&entry.path)
            {
                if meta.is_dir() {
                    explicit_dirs.insert((entry.base.clone(), rel.to_path_buf()));
                }
                if send_implied_dirs {
                    self.filter_chain.set_transfer_root(entry.base.clone());
                    *skipped = engine::local_copy::excluded_operand_is_skipped(
                        entry.name_type.is_dotdir(),
                        true,
                        !self.filter_chain.allows(rel, meta.is_dir()),
                    );
                }
            }
        }

        // Emit implied parent directory entries for files-from paths that
        // contain subdirectories. Without these entries the receiver cannot
        // create the parent directories needed for nested files.
        // upstream: flist.c:send_implied_dirs() - creates directory entries
        // for every intermediate path component of a --files-from entry.
        //
        // upstream: flist.c:2468 - `filter_list.head = filter_list.tail = NULL;
        // /* Don't filter implied dirs. */`. The implied-parent emission is
        // structurally exempt from the filter chain: it stats and pushes each
        // ancestor directly, never consulting the exclude rules. Seeding this
        // set from `explicit_dirs` broke that exemption for an ancestor that is
        // ALSO an explicit --files-from entry - emission was delegated to the
        // filtered top-level walk, so an `--exclude` matching that parent
        // dropped it from the list entirely and a real upstream receiver
        // rejected the orphaned child ("ABORTING due to invalid path from
        // sender", flist.c:3228 exit 4 under inc-recurse, generator.c:1715
        // exit 2 without it). Starting empty restores the exemption and
        // reproduces upstream's two `make_file()` calls for a directory that is
        // both an implied parent and an unfiltered explicit argument: the
        // duplicate rides the wire exactly as upstream sends it and the
        // receiver merges the pair in `flist_sort_and_clean()`
        // (flist.c:3559-3562, oc: `flist::sort::resolve_duplicate`).
        //
        // The loop records every ancestor it pushes; the difference set
        // `implied_only_dirs` is later consulted by
        // `try_walk_source_entry_dedup` to suppress the top-level walk for
        // ancestors that upstream never walks (not explicit arguments).
        let mut emitted_dirs: HashSet<(PathBuf, PathBuf)> = HashSet::new();
        // Entries the ownership walk refused while their implied parents were
        // considered, so the main loop reports the refusal without walking the
        // entry - and printing upstream's untrusted-symlink notice - twice.
        let mut refused: HashMap<PathBuf, io::Error> = HashMap::new();
        // upstream: flist.c:2994-2997 sends an argument's implied parents just
        // before the argument itself, so each entry's parents are held here and
        // pushed when the main loop reaches that entry.
        let mut implied: Vec<Vec<(FileEntry, PathBuf)>> = std::iter::repeat_with(Vec::new)
            .take(entries.len())
            .collect();
        // upstream: options.c:2252-2253 - `if (!relative_paths) implied_dirs = 0;`.
        // Under --no-relative (relative_paths == 0) the sender FLATTENS every
        // --files-from entry to its transmitted name and emits NO implied parent
        // directories (flist.c:2983 gates the send on `implied_dirs`, which is
        // forced off). Without this gate oc emits an intermediate `sub` dir that
        // an upstream receiver rejects as an unrequested file-list name (exit 4).
        // upstream: flist.c:2780 - `if (relative_paths && protocol_version
        // >= 30) implied_dirs = 1;` forces flagged implied parent dirs at
        // protocol >= 30 regardless of --no-implied-dirs; at protocol < 30 the
        // flag is honoured (flist.c:2983 `else if (implied_dirs && ...)`), so
        // --no-implied-dirs omits the implied parents from the --files-from
        // flist and the receiver recreates them via make_path (generator.c:1718)
        // without their source metadata. Mirror the same gate as the positional
        // path (build_file_list): emit only in relative mode, and then when
        // implied dirs are on OR the protocol forces them. When suppressed,
        // `emitted_dirs` stays empty, so `implied_only_dirs` below is empty and
        // the explicit top-level walk is left untouched (dedup unchanged).
        if send_implied_dirs {
            for (index, ((entry, parents), skipped)) in entries
                .iter()
                .zip(implied.iter_mut())
                .zip(&implies_no_parents)
                .enumerate()
            {
                if *skipped || dir_failures.contains_key(&index) {
                    continue;
                }
                // upstream: flist.c:2948-2957 - an entry whose stat fails is
                // dropped before flist.c:2983 sends its implied parents, so a
                // parent the ownership walk refuses is never listed either.
                if let Some(error) =
                    self.files_from_walk_refusal(&entry.path, &entry.base, entry.name_type)
                {
                    refused.insert(entry.path.clone(), error);
                    continue;
                }
                if let Ok(rel) = entry.path.strip_prefix(&entry.base) {
                    // Walk each ancestor of the relative path and emit a
                    // directory entry when we haven't seen it yet.
                    let mut ancestor = PathBuf::new();
                    for component in rel.parent().into_iter().flat_map(Path::components) {
                        ancestor.push(component);
                        let key = (entry.base.clone(), ancestor.clone());
                        if emitted_dirs.contains(&key) {
                            continue;
                        }
                        let full = entry.base.join(&ancestor);
                        // upstream: flist.c:2455-2457 - send_implied_dirs() sets
                        // `copy_links = xfer_dirs = 1` around the ancestor loop, so
                        // the implied-parent stat FOLLOWS symlinks. symlink_metadata
                        // reports a symlinked ancestor as a non-directory and drops
                        // it, leaving the receiver with `link/file` and no `link`;
                        // an upstream receiver rejects that with "ABORTING due to
                        // invalid path from sender" (flist.c:3228, exit 4).
                        let meta = match std::fs::metadata(&full).map(EntryMetadata::from) {
                            Ok(m) if m.is_dir() => m,
                            _ => continue,
                        };
                        // upstream: flist.c:2627 - implied dirs are sent with
                        // ALL_FILTERS (2).
                        let Ok(mut file_entry) =
                            self.create_entry(&full, ancestor.clone(), &meta, 2)
                        else {
                            continue;
                        };
                        // upstream: flist.c:2467 - implied parents clear
                        // FLAG_CONTENT_DIR so a real upstream receiver does
                        // not scan them for --delete (over-delete data loss).
                        mark_implied_dir(&mut file_entry);
                        parents.push((file_entry, full));
                        // Record the ancestor only once an entry has actually been
                        // emitted. Marking a skipped ancestor as handled suppresses
                        // every later retry AND adds it to `implied_only_dirs`, which
                        // then suppresses the explicit top-level walk that could still
                        // have emitted it - so the parent disappears from the list
                        // entirely.
                        emitted_dirs.insert(key);
                    }
                }
            }
        }

        // Directories emitted purely as implied parents of some other entry
        // (i.e. not also listed explicitly in --files-from). upstream only ever
        // walks the arguments themselves (flist.c:2716 `send_if_directory()` is
        // reached from the argument loop); `send_implied_dirs()` emits an
        // ancestor as a bare entry and never recurses into it. Walking one here
        // would inject its whole subtree, and those names ARE unrequested -
        // upstream's `implied_filter_list` check (flist.c:1372) rejects them.
        // Explicit --files-from dirs stay walkable so their recursive contents
        // continue to flow normally.
        let implied_only_dirs: HashSet<(PathBuf, PathBuf)> =
            emitted_dirs.difference(&explicit_dirs).cloned().collect();

        // Walk each listed file using its own per-entry base so that the
        // wire-side relative name reflects the `/./` anchor split (e.g.
        // `from/./dir/subdir` transmits as `dir/subdir`, not
        // `from/dir/subdir`).
        for (index, (entry, parents)) in entries.iter().zip(implied).enumerate() {
            // upstream: flist.c:2927-2932 - a line whose directory part
            // cannot be entered goes to bad_path before its name is stat'd.
            if let Some(error) = dir_failures.get(&index) {
                self.report_change_dir_failure(&entry.base, error);
                continue;
            }
            // upstream: flist.c:2502-2522 - pre-stat each --files-from entry
            // and apply missing_args handling before walk_path. This separates
            // "source never existed" (ENOENT at flist time) from "source vanished
            // during recursive walk" (ENOENT during child traversal).
            if let Some(error) = refused.get(&entry.path) {
                self.report_files_from_refusal(&entry.path, error);
                continue;
            }
            for (parent, full) in parents {
                self.push_file_item(parent, full);
            }
            let scoped: HashSet<PathBuf> = implied_only_dirs
                .iter()
                .filter(|(b, _)| b == &entry.base)
                .map(|(_, rel)| rel.clone())
                .collect();
            if entry.path == entry.base {
                self.files_from_dir_metadata = entered_dirs.get(&index).cloned();
            }
            // upstream: options.c:2371-2372 - `if (files_from) { ... if
            // (xfer_dirs < 0) xfer_dirs = 1; }`. A --files-from run always
            // transfers directories, so the flist.c:2963 skip is inert here.
            if !self.try_walk_source_entry_dedup(
                &entry.base,
                &entry.path,
                Some(&scoped),
                true,
                entry.name_type,
                false,
            )? {
                continue;
            }
        }

        // upstream: flist.c:2068-2092 send_file1() - drop entries whose names
        // cannot be strictly transcoded under --iconv before ndx assignment and
        // INC_RECURSE segmentation, so sender/receiver ndx values stay aligned.
        // The --files-from build path runs send_file_name() per source exactly
        // like the recursive walk, so the same strict drop applies here.
        self.drop_unconvertible_entries();

        self.sort_and_clean_file_list();

        // upstream: flist.c:828-835 - numbered in send order. Under INC_RECURSE
        // the send order only exists once the list is partitioned, so
        // `reorder_and_build_segments` numbers it instead.
        #[cfg(any(unix, windows))]
        if self.config.flags.hard_links && !self.inc_recurse() {
            self.assign_hardlink_indices();
        }

        self.timing.flist_build_end = Some(Instant::now());
        self.collect_id_mappings()?;

        Ok(self.file_list.len())
    }

    /// Enters the directory part of every `--files-from` line that has one.
    ///
    /// Returns the lines whose directory could not be entered, with the
    /// error, and the entered directory's attributes for each line that sends
    /// that directory itself as `.`: a dot-dir name or the line that emits the
    /// implied root `.`. A directory entered successfully is remembered for
    /// the next line naming the same directory; a failure is retried, and
    /// reported, for every line naming it.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2927-2932` - `change_pathname(NULL, dir, -dirlen)` unless
    ///   `dir` equals `lastdir`; failure goes to `bad_path`
    /// - `flist.c:661-702` `change_pathname()`
    fn enter_files_from_dirs(
        &self,
        base_dir: &Path,
        entries: &[super::filters::FilesFromEntry],
    ) -> (HashMap<usize, io::Error>, HashMap<usize, EntryMetadata>) {
        let mut failures = HashMap::new();
        let mut entered = HashMap::new();
        let mut lastdir: Option<(&Path, EntryMetadata)> = None;
        for (index, entry) in entries.iter().enumerate() {
            if entry.base == base_dir {
                continue;
            }
            let meta = match &lastdir {
                Some((dir, meta)) if *dir == entry.base => meta.clone(),
                _ => match self.enter_files_from_dir(&entry.base) {
                    Ok(meta) => {
                        lastdir = Some((&entry.base, meta.clone()));
                        meta
                    }
                    Err(error) => {
                        failures.insert(index, error);
                        continue;
                    }
                },
            };
            if entry.path == entry.base || entry.implied_dot {
                entered.insert(index, meta);
            }
        }
        (failures, entered)
    }

    /// Sorts the built list into NDX order and, under INC_RECURSE, cleans it,
    /// keeping `source_bases` and `send_positions` aligned with it.
    ///
    /// The list arrives in send order, so the sort's permutation is the send
    /// position of every entry.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3059` - `flist_sort_and_clean(flist, 0)` runs after the
    ///   entries are written.
    /// - `flist.c:3803` - `--qsort` sorts unstably; below protocol 29 a
    ///   directory sorts as a plain item.
    /// - `flist.c:3274-3285` - a non-incremental sender skips the clean pass and
    ///   transmits every entry, so the receiver's tombstones keep both sides'
    ///   NDX numbering aligned. Only under INC_RECURSE does the sender clean.
    fn sort_and_clean_file_list(&mut self) {
        let pre29 = self.protocol.as_u8() < 29;
        {
            let _t = PhaseTimer::new("file-list-sort");
            self.send_positions =
                self.file_list
                    .sort_with_parallel(&mut self.source_bases, self.config.qsort, pre29);
        }
        if self.inc_recurse() {
            let mut columns: Vec<_> = std::mem::take(&mut self.source_bases)
                .into_iter()
                .zip(std::mem::take(&mut self.send_positions))
                .collect();
            self.file_list.dedup_with_parallel(&mut columns, true, true);
            (self.source_bases, self.send_positions) = columns.into_iter().unzip();
        }
    }

    /// Moves the last `tail` entries ahead of the `len` entries before them,
    /// which start at `start`, keeping `source_bases` aligned.
    ///
    /// The list is still in send order when this runs, so this reorders what
    /// goes out on the wire.
    fn move_tail_ahead_of(&mut self, start: usize, len: usize) {
        let tail = self.file_list.len() - start - len;
        if tail == 0 || len == 0 {
            return;
        }
        self.file_list.as_mut_vec()[start..].rotate_right(tail);
        self.source_bases[start..].rotate_right(tail);
    }

    /// Emits the synthetic `.` transfer root that a `--relative` operand
    /// beginning with a bare `./` implies.
    ///
    /// The `.` maps to the sender's current directory. It carries
    /// FLAG_IMPLIED_DIR with FLAG_CONTENT_DIR cleared so a real receiver does
    /// not scope `--delete` over the destination root.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2929-2931` - `send_file_name(".", ..., (flags |
    ///   FLAG_IMPLIED_DIR) & ~FLAG_CONTENT_DIR, ...)`. It goes through
    ///   send_file1(), which drops a directory when `xfer_dirs` is off
    ///   ("skipping directory ."), so the `.` rides the wire only with `-r`,
    ///   `-d` or list-only (--files-from forces `xfer_dirs` and builds through
    ///   `build_file_list_with_base` instead).
    fn emit_implied_dot_dir(&mut self) -> io::Result<()> {
        let xfer_dirs =
            self.config.flags.recursive || self.config.flags.dirs || self.config.flags.list_only;
        if !xfer_dirs {
            return Ok(());
        }
        let dot_root = Path::new(".");
        if let Ok(meta) = std::fs::symlink_metadata(dot_root).map(EntryMetadata::from)
            && meta.is_dir()
        {
            // upstream: flist.c:3007 - the implied dot dir is sent with
            // NO_FILTERS (0).
            let mut dot_entry = self.create_entry(dot_root, PathBuf::from("."), &meta, 0)?;
            mark_implied_dir(&mut dot_entry);
            self.push_file_item(dot_entry, dot_root.to_path_buf());
        }
        Ok(())
    }

    /// Emits a directory entry for every implied ancestor of a `--relative`
    /// source path between `base` and `path`.
    ///
    /// Without inc-recurse, upstream rsync requires every parent directory of
    /// a relative source to be present in the file list so the receiver's
    /// `flist_find_name()` lookup at `generator.c:1702` succeeds. This walks
    /// from the path closest to `base` down to the source itself (exclusive),
    /// stat-ing each ancestor and recording it once via `implied_seen` to
    /// deduplicate across multiple source arguments.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2398-2477` - `send_implied_dirs()`
    /// - `generator.c:1689-1704` - parent dir presence check
    fn emit_implied_parents(
        &mut self,
        base: &Path,
        path: &Path,
        implied_seen: &mut HashSet<PathBuf>,
    ) -> io::Result<()> {
        let relative = path.strip_prefix(base).unwrap_or(path);
        let parent = match relative.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => return Ok(()),
        };

        // Build ancestor list from shallowest to deepest, excluding the
        // source path itself (which walk_path will record).
        let mut ancestors: Vec<PathBuf> = Vec::new();
        let mut current = parent.to_path_buf();
        loop {
            ancestors.push(current.clone());
            match current.parent() {
                Some(p) if !p.as_os_str().is_empty() => current = p.to_path_buf(),
                _ => break,
            }
        }

        for relative_ancestor in ancestors.into_iter().rev() {
            if !implied_seen.insert(relative_ancestor.clone()) {
                continue;
            }
            let full = base.join(&relative_ancestor);
            // upstream: flist.c:2214 - `copy_links = 1` is set before
            // emitting implied parents, so stat() follows symlinks. On
            // macOS /var is a symlink to /private/var; using
            // symlink_metadata would skip it (is_dir() false for a
            // symlink), breaking the ancestor chain.
            let meta = match std::fs::metadata(&full).map(EntryMetadata::from) {
                Ok(m) if m.is_dir() => m,
                Ok(_) => continue,
                // upstream: flist.c:2507-2516 send_implied_dirs() sends each
                // parent through send_file_name() -> make_file(), which reports
                // a failed stat (flist.c:1672-1697) with copy_links forced on
                // (flist.c:2504): `file has vanished` and IOERR_VANISHED for
                // ENOENT.
                Err(e) => {
                    self.report_child_stat_error(&full, &e, true);
                    continue;
                }
            };
            // upstream: flist.c:2627 - implied dirs are sent with ALL_FILTERS (2).
            if let Ok(mut entry) = self.create_entry(&full, relative_ancestor, &meta, 2) {
                // upstream: flist.c:2467 - implied parents clear FLAG_CONTENT_DIR
                // so a real upstream receiver does not scan them for --delete.
                mark_implied_dir(&mut entry);
                self.push_file_item(entry, full);
            }
        }

        Ok(())
    }
}

/// Whether an operand carries upstream's DOTDIR marker.
///
/// The marker is a trailing `/`, a trailing `/.`, or the bare `.` itself. It
/// means "transfer the CONTENTS of this directory" rather than the directory
/// entry, and it carries a second consequence that is easy to miss: it makes
/// `link_stat()` follow a symlink-to-directory *unconditionally*, with no
/// `--copy-dirlinks` required. Without that, `host:current/` where
/// `current -> releases/2026-08-25` is `lstat`ed as a symlink, the walk never
/// descends, and the transfer silently delivers nothing.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/flist.c:2840-2845` - a trailing slash sets `DOTDIR_NAME`.
/// - `rsync-3.5.2/flist.c:2855` - a trailing `/.` sets it too.
/// - `rsync-3.5.2/flist.c:2948` - `link_stat(fbuf, &st, copy_dirlinks ||
///   name_type != NORMAL_NAME)`; the second disjunct is this marker.
pub(super) fn operand_has_dotdir_marker(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes == b"." || bytes.ends_with(b"/") || bytes.ends_with(b"/.")
}

/// Upstream's `name_type` for a source operand or `--files-from` line
/// (`flist.c:117-119`).
///
/// It is decided once from the name as given and kept after the transmitted
/// name has lost its marker, so the walk never re-derives it from a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameType {
    /// `NORMAL_NAME`.
    Normal,
    /// `SLASH_ENDING_NAME`: a `--relative` name that ended in `/`
    /// (`flist.c:2903-2908`).
    SlashEnding,
    /// `DOTDIR_NAME`: `.`, or a name ending in `/` or `/.`
    /// (`flist.c:2835-2856`, `:2896-2906`).
    DotDir,
}

impl NameType {
    /// Classifies a command-line operand from its spelling: `.`, a trailing
    /// `/` or a trailing `/.` is a `DOTDIR_NAME`.
    pub(super) fn from_operand(path: &Path) -> Self {
        if operand_has_dotdir_marker(path) {
            Self::DotDir
        } else {
            Self::Normal
        }
    }

    /// Whether a leaf symlink is followed when the name is stat'd: upstream's
    /// `copy_dirlinks || name_type != NORMAL_NAME` (`flist.c:2948`).
    pub fn follows_symlink(self) -> bool {
        self != Self::Normal
    }

    /// Whether a directory is listed with its contents without `-r`:
    /// upstream's `xfer_dirs && name_type != NORMAL_NAME` (`flist.c:3003`).
    pub fn lists_contents(self) -> bool {
        self != Self::Normal
    }

    /// Whether the name is exempt from the exclude checks: upstream's
    /// `name_type != DOTDIR_NAME` guards at `flist.c:2949` and `:2969-2972`
    /// ("A dot-dir should not be excluded!").
    pub fn is_dotdir(self) -> bool {
        self == Self::DotDir
    }
}

/// Is this operand's last path component `..`?
///
/// Upstream does not stat such an operand as typed. It APPENDS `/.` and marks
/// it `DOTDIR_NAME`:
///
/// ```text
/// } else if (len > 1 && fbuf[len-1] == '.' && fbuf[len-2] == '.'
///     && (len == 2 || fbuf[len-3] == '/')) {
///         fbuf[len++] = '/';
///         fbuf[len++] = '.';
///         fbuf[len] = '\0';
///         name_type = DOTDIR_NAME;
/// ```
///
/// so the last-`/` split at `flist.c:2850-2861` cuts `src/../.` into
/// `dir = "src/.."` and `fn = "."`. The parent directory becomes the walk root
/// and its CONTENTS ride the wire under their own names - identical to the
/// trailing-slash spelling, which is why this feeds
/// [`non_relative_walk_base`]'s existing DOTDIR branch rather than a second one.
///
/// Without it `Path::parent()` hands the walk a base of `src` and a path of
/// `src/..`, whose lexical `strip_prefix` leaves the transmitted name `..` -
/// a name every conforming receiver rejects
/// ("ABORTING due to unsafe pathname from sender: ..").
///
/// # Scope: NOT under `--relative`
///
/// `flist.c:2821-2823` short-circuits the whole marker chain to `NORMAL_NAME`
/// when `relative_paths` is set; a `..` in the ACTIVE part of a `--relative`
/// operand is rejected instead, at `flist.c:2898-2907`. The scoping is
/// structural: the sole caller is [`non_relative_walk_base`], which IS the
/// `else` arm of that same test (`flist.c:2850` `if (!relative_paths)`).
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/flist.c:2846-2853` - the append and `DOTDIR_NAME`.
/// - `rsync-3.5.2/flist.c:2832-2834` - the `--relative` short-circuit above it.
/// - `rsync-3.5.2/flist.c:2909-2918` - the `--relative` `..` rejection.
pub(super) fn operand_ends_in_parent_dir(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let len = bytes.len();
    len > 1
        && bytes[len - 1] == b'.'
        && bytes[len - 2] == b'.'
        && (len == 2 || bytes[len - 3] == b'/')
}

/// Normalises a `--relative` operand into the name that rides the wire.
///
/// Upstream runs the operand through
/// `clean_fname(fn, CFN_KEEP_TRAILING_SLASH | CFN_DROP_TRAILING_DOT_DIR)` and
/// then strips the trailing `/` that flag deliberately left in place, keeping
/// only the fact that it was there in `name_type`
/// (`SLASH_ENDING_NAME` / `DOTDIR_NAME`). The marker is therefore never part of
/// the transmitted name: `-R src/d/` and `-R src/d/.` both send `src/d`.
///
/// Leaving the marker in the name is not cosmetic. `src/d/` sorts AFTER its own
/// child `src/d/f.txt` under `f_name_cmp`, so the receiver's generator walks the
/// list in an order the sender never intended and the NDX echo desynchronises
/// ("sender echoed NDX 4 but expected 2", exit 12). The `/.` spelling produces
/// `src/d/./f.txt` names that only survive because the destination filesystem
/// happens to collapse them.
///
/// `Path::components()` performs exactly the cleaning upstream's flags select:
/// interior `.` components and redundant separators are dropped, a trailing `/`
/// or `/.` disappears, and `..` is preserved verbatim (upstream rejects `..` in
/// the active part of a relative path at `flist.c:2898-2908`). It is also the
/// only spelling that parses a Windows path PREFIX (`C:\`, `\\?\`, UNC)
/// correctly; a hand-rolled byte scan for separators would corrupt those.
///
/// # Separators on Windows
///
/// `components().collect()` re-joins with the PLATFORM separator, so on Windows
/// this returns `src\d` for `src/d/`. That is correct at this layer, and it is
/// not a new condition: every recursive child name is built with
/// `PathBuf::push`/`join`, which has appended `\` on Windows since long before
/// this function existed (`src/d` + `f.txt` = `src/d\f.txt`). Nothing
/// downstream reads the local separator - all three consumers normalise:
///
/// - the wire encoder: `FileListWriter::write_entry()` takes
///   `FileEntry::name_bytes()` (`protocol/src/flist/write/mod.rs:470`), which
///   is `wire_path::path_bytes_to_wire()` and folds `\` to `/`;
/// - the sort that the NDX stream depends on: `sort.rs` and `name_cmp.rs`
///   compare `name_bytes()` / `path_bytes_to_wire(dirname())`, so ordering is
///   decided on `/`-separated bytes;
/// - filter matching: `filters/src/compiled/pattern.rs:path_match_bytes()`
///   folds `\` to `/` before `wildmatch()`.
///
/// The unit test therefore asserts the WIRE bytes, not the local `OsStr`: that
/// is the invariant with meaning, and it holds identically on both platforms.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/flist.c:2893` - `len = clean_fname(fn, CFN_KEEP_TRAILING_SLASH
///   | CFN_DROP_TRAILING_DOT_DIR);`
/// - `rsync-3.5.2/flist.c:2902-2908` - `else if (fn[len-1] == '/') { fn[--len] =
///   '\0'; ... name_type = SLASH_ENDING_NAME; }`
fn clean_relative_name(path: &Path) -> PathBuf {
    let cleaned: PathBuf = path.components().collect();
    if cleaned.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        cleaned
    }
}

/// Splits a source path for `--relative` mode into (base, full path).
///
/// Mirrors upstream rsync's `--relative` handling in `flist.c:2874-2907`:
///
/// - When the path contains `/./`, everything before the anchor becomes the
///   base (treated as `dir` upstream) and everything after becomes the
///   transmitted relative name.
/// - Without an anchor, the entire path is the relative name. Absolute paths
///   keep their root; the receiver strips the leading `/` post-sort
///   (`flist.c:3314-3327`). Relative paths use `.` as the base so
///   `strip_prefix` yields the original path verbatim.
///
/// The returned `base` is what `walk_path` strips from each child path to
/// compute its wire-side relative name.
///
/// # The daemon module root
///
/// `module_root` is upstream's `module_dir`, present only in a daemon server
/// process that has selected a module. Upstream's sender never sees an
/// absolute operand there: `glob_expand_module()` (`util1.c:884`) strips the
/// `MODULE/` prefix the client sent and `sanitize_path(NULL, argv[i], "", 0,
/// SP_KEEP_DOT_DIRS)` (`options.c:2414`) re-roots whatever is left at the
/// module, so the positional reaching `flist.c:3395` is already
/// module-relative and the `curr_dir` it is named against is the module root
/// the server `chdir()`ed into (`clientserver.c:1059`).
///
/// oc-rsync resolves each positional to an absolute on-disk path instead of
/// `chdir()`ing, so the module root has to be re-supplied here. Without it the
/// no-anchor branch below falls to `base = "/"`, the transmitted name becomes
/// the daemon's own filesystem path, and every `--relative` daemon pull either
/// materialises that path at the client or is refused by the receiver's
/// `rejecting unrequested file-list name` check (`flist.c:1369-1370`).
///
/// The anchor branch needs no such treatment: a `/./` operand already carries
/// its own base, which is upstream's `dir` half and the directory upstream
/// `change_pathname()`s into (`flist.c:2918`).
fn relative_walk_base(path: &Path, module_root: Option<&Path>) -> (PathBuf, PathBuf) {
    // upstream: flist.c:2874 - `if ((p = strstr(fbuf, "/./")) != NULL)`
    if let Some(anchor) = find_dot_dir_anchor(path) {
        let path_str = path.as_os_str().to_string_lossy();
        let (head, tail) = path_str.split_at(anchor);
        // Skip the "/./" separator (3 chars) and any extra leading slashes.
        let rest = tail[3..].trim_start_matches('/');
        let base = if head.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(head)
        };
        // upstream: flist.c:2921-2924 - an empty remainder is forced to `.`,
        // which after the `chdir(dir)` IS the base directory. The DOTDIR
        // marker that made it so does not travel in the name; it travels in
        // `name_type`, which the caller reads off the raw operand.
        let full = if rest.is_empty() {
            base.clone()
        } else {
            clean_relative_name(&base.join(rest))
        };
        return (base, full);
    }

    // upstream: clientserver.c:1063 - a daemon server serves from the module
    // root, so that root is the `curr_dir` the operand is named against and the
    // transmitted name is the module-relative tail, never the server's path.
    if let Some(root) = module_root
        && path.starts_with(root)
    {
        return (root.to_path_buf(), path.to_path_buf());
    }

    // upstream: flist.c:2834 - no "/./" anchor: the entire path is the
    // relative name. Use "/" as base for absolute paths (the leading slash is
    // stripped by the receiver per flist.c:3314) and "." for relative paths.
    let base = if path.has_root() {
        PathBuf::from("/")
    } else {
        PathBuf::from(".")
    };
    (base, clean_relative_name(path))
}

/// Returns true when a positional operand carries a bare leading `./` anchor
/// that upstream's `implied_dot_dir` trigger recognises.
///
/// Upstream computes the operand's transmitted name `fn` - everything after the
/// first `/./` split, with any leading slashes skipped - and fires when
/// `*fn == '.' && fn[1] == '/' && fn[2]` (`flist.c:2604-2609`). A bare `.` or
/// `./` (no third byte) does not qualify, matching `has_leading_dot_anchor` on
/// the `--files-from` path.
fn operand_sets_implied_dot(path: &Path) -> bool {
    let Some(s) = path.as_os_str().to_str() else {
        return false;
    };
    // upstream: flist.c:2602 - split on the first `/./`; the transmitted name is
    // everything after it (leading slashes skipped). Without a `/./` the whole
    // operand is the name.
    let fn_part = match s.find("/./") {
        Some(idx) => s[idx + 3..].trim_start_matches('/'),
        None => s,
    };
    let b = fn_part.as_bytes();
    b.len() > 2 && b[0] == b'.' && b[1] == b'/'
}

/// Whether a `--relative` operand's names are sent with a leading `/`.
///
/// Follows the branch order of [`relative_walk_base`]. A `/./` pivot moves the
/// name past the marker (upstream: flist.c:2874-2884) and a daemon's
/// positional is named against its module root, so neither is rooted. What is
/// left is upstream's `fn = fbuf` (flist.c:2887-2888): the whole operand is
/// the name, and an absolute one keeps its slash. The sender never strips it
/// (flist.c:3070); the receiver does, after its sort (flist.c:3316-3319).
fn relative_name_is_rooted(path: &Path, module_root: Option<&Path>) -> bool {
    path.has_root()
        && find_dot_dir_anchor(path).is_none()
        && !module_root.is_some_and(|root| path.starts_with(root))
}

/// Locates the byte offset of `/./` in a path, used as the `--relative`
/// anchor separator.
fn find_dot_dir_anchor(path: &Path) -> Option<usize> {
    let s = path.as_os_str().to_str()?;
    s.find("/./")
}

/// Picks the `(base, path)` pair for a non-`--relative` positional, matching
/// upstream `flist.c:2861-2872`: split the path on its LAST `/`, take the
/// prefix as the base directory and the suffix as the file name. The full
/// path is preserved so callers can pass it to `link_stat`, but `base` is
/// what `walk_path_with_metadata` strips to compute the wire-side relative
/// name. For a path with no `/` separator (i.e. a bare basename), the base
/// is `.` so `strip_prefix` is a no-op and the entry surfaces under its
/// own name.
///
/// Examples:
///   * `/srv/mod/foo`  -> base=`/srv/mod`,  path=`/srv/mod/foo`
///   * `/srv/mod/foo/` -> base=`/srv/mod`,  path=`/srv/mod/foo/`
///   * `/srv/mod/`     -> base=`/srv/mod/`, path=`/srv/mod/`     (dotdir)
///   * `/`             -> base=`/`,         path=`/`             (dotdir)
///   * `foo`           -> base=`.`,         path=`foo`
fn non_relative_walk_base(path: &Path) -> (PathBuf, PathBuf) {
    // Upstream's DOTDIR_NAME branch (flist.c:2834-2856) preserves the marker
    // to signal "transfer the contents only". Preserve base == path so
    // `walk_path_with_metadata`'s `relative.is_empty()` branch still emits `.`
    // for the source root. Both spellings of the marker take this branch: a
    // trailing `/.` is DOTDIR just as much as a trailing `/`, and routing it
    // through `Path::parent()` instead would name the entries under the
    // operand's own basename rather than transferring its contents.
    // A trailing `..` is the third DOTDIR spelling (flist.c:2835-2842 appends
    // `/.` to reach exactly this branch). Ungated here because this function IS
    // the `!relative_paths` arm - flist.c:2850 `if (!relative_paths)`.
    if operand_has_dotdir_marker(path) || operand_ends_in_parent_dir(path) {
        return (path.to_path_buf(), path.to_path_buf());
    }
    // `Path::parent()` returns the parent directory or `None` for a path
    // whose final component is the root or a bare basename. The bare-name
    // case is normalised to `.` so `strip_prefix` becomes a no-op and the
    // entry surfaces under its own name, matching upstream's
    // `fn = fbuf; dir = NULL -> chdir(NULL)` no-op.
    let parent = path.parent().map(|p| {
        if p.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            p.to_path_buf()
        }
    });
    match parent {
        Some(base) => (base, path.to_path_buf()),
        None => (path.to_path_buf(), path.to_path_buf()),
    }
}

#[cfg(test)]
pub(super) use protocol::flist::apply_permutation_in_place;

#[cfg(test)]
mod relative_operand_name_tests {
    use super::{operand_has_dotdir_marker, relative_walk_base};
    use protocol::flist::FileEntry;
    use std::path::{Path, PathBuf};

    /// The bytes `path` would contribute to a transmitted file-list name.
    ///
    /// Routed through the production encoder rather than a reimplementation:
    /// `FileEntry::name_bytes()` is what `FileListWriter::write_entry()` calls
    /// (`protocol/src/flist/write/mod.rs:470`), and it applies
    /// `wire_path::path_bytes_to_wire()`. Asserting here rather than on the
    /// local `OsStr` makes the expectation platform-independent AND pins the
    /// byte that actually leaves the process.
    fn wire_name(path: &Path) -> String {
        let entry = FileEntry::new_file(PathBuf::from(path), 0, 0o644);
        String::from_utf8_lossy(&entry.name_bytes()).into_owned()
    }

    /// upstream: flist.c:2893-2908 - the `--relative` transmitted name is
    /// `clean_fname(fn, CFN_KEEP_TRAILING_SLASH | CFN_DROP_TRAILING_DOT_DIR)`
    /// with the trailing `/` then stripped. The marker never travels in the
    /// name; it travels in `name_type`.
    ///
    /// A name that keeps its marker (`src/d/`) sorts AFTER its own child
    /// `src/d/f.txt` under `f_name_cmp`, which desynchronises the NDX stream
    /// ("sender echoed NDX 4 but expected 2", exit 12). The `/.` spelling
    /// leaks `src/d/./f.txt` names instead.
    ///
    /// ⚠ Compared as wire BYTES, never as `Path`/`PathBuf`. `PathBuf`'s
    /// `PartialEq` compares `components()`, under which `"src/d/"`,
    /// `"src/d/."` and `"src/d"` are all EQUAL - the exact distinction this
    /// test exists to make. A `PathBuf` comparison here passes even with the
    /// normalisation deleted.
    ///
    /// ⚠ And compared as WIRE bytes, not local `OsStr` bytes. `clean_fname`'s
    /// stand-in here is `Path::components().collect()`, which re-joins with the
    /// PLATFORM separator - so on Windows the local `PathBuf` is `src\d` where
    /// on Unix it is `src/d`. That difference is correct and invisible past this
    /// layer (see `clean_relative_name`'s note on the three normalisation
    /// boundaries); an `OsStr` expectation would be a platform-conditional
    /// literal asserting the wrong thing. `wire_name()` asserts the byte the
    /// peer actually reads, identically on both platforms, and still
    /// discriminates: `src/d/` encodes as `b"src/d/"`, not `b"src/d"`.
    #[test]
    fn relative_operand_name_drops_the_marker_upstream_normalises_away() {
        // (operand, expected base, expected transmitted path)
        let cases: [(&str, &str, &str); 8] = [
            ("src/d", ".", "src/d"),
            ("src/d/", ".", "src/d"),
            ("src/d/.", ".", "src/d"),
            ("/abs/d/", "/", "/abs/d"),
            ("/abs/d/.", "/", "/abs/d"),
            // A `/./` anchor splits first (flist.c:2863); the remainder is then
            // normalised the same way.
            ("src/./d/", "src", "src/d"),
            ("src/./d/.", "src", "src/d"),
            // An empty remainder is upstream's `fn = "."` after `chdir(dir)`,
            // which IS the base directory (flist.c:2910-2913).
            ("src/./", "src", "src"),
        ];

        for (operand, want_base, want_path) in cases {
            // `None` is the non-daemon arm: every case above expects the walk
            // base derived from the operand itself (`.`, `/`, or the `/./`
            // head), never a served module root.
            let (base, path) = relative_walk_base(Path::new(operand), None);
            assert_eq!(
                (wire_name(&base), wire_name(&path)),
                (want_base.to_owned(), want_path.to_owned()),
                "relative_walk_base({operand:?}); local paths were ({base:?}, {path:?})"
            );
        }
    }

    /// The marker survives the normalisation as a separate fact, read off the
    /// operand as typed. This is upstream's `name_type != NORMAL_NAME`, the
    /// second disjunct of the `link_stat` follow at flist.c:2937 - without it
    /// the normalisation above would silently disarm the follow.
    #[test]
    fn the_marker_survives_the_normalisation_as_name_type() {
        for yes in ["src/d/", "src/d/.", "src/./", "src/./d/", ".", "/"] {
            assert!(
                operand_has_dotdir_marker(Path::new(yes)),
                "{yes:?} must count as name_type != NORMAL_NAME"
            );
        }
        for no in ["src/d", "/abs/d", "src/./d", "d"] {
            assert!(
                !operand_has_dotdir_marker(Path::new(no)),
                "{no:?} must count as NORMAL_NAME"
            );
        }
    }
}

#[cfg(test)]
mod implied_dot_tests {
    use super::operand_sets_implied_dot;
    use std::path::Path;

    /// upstream: flist.c:2619-2620 - `implied_dot_dir` fires for a bare leading
    /// `./` with content after it, whether the operand is bare or the remainder
    /// of a `/./` split; it never fires for `.`/`./`, a plain relative name, an
    /// absolute path, or a `/./` anchor whose remainder is a plain name.
    #[test]
    fn detects_leading_dot_anchor_like_upstream() {
        for yes in ["./a", "./a/b/file", "./x/", "/abs/././x"] {
            assert!(
                operand_sets_implied_dot(Path::new(yes)),
                "expected {yes:?} to arm implied_dot_dir"
            );
        }
        for no in [".", "./", "a/b/file", "/abs/a/b/file", "/abs/./a/b/file"] {
            assert!(
                !operand_sets_implied_dot(Path::new(no)),
                "expected {no:?} to NOT arm implied_dot_dir"
            );
        }
    }
}
