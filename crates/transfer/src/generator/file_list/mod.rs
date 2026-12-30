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
//! - `literal_operands` - The form in which operands are opened on Windows
//!
//! # Upstream Reference
//!
//! - `flist.c:2827` - `send_file_list()` main file list builder
//! - `flist.c:1744` - `send_file_entry()` per-file encoding
//! - `hlink.c:match_hard_links()` - post-sort hardlink index assignment

mod batch_stat;
mod entry;
mod flist_checksums;
mod hardlinks;
mod iconv;
mod inc_recurse;
mod literal_operands;
mod walk;

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use fast_io::EntryMetadata;

use logging::PhaseTimer;
use protocol::flist::FileEntry;

use self::literal_operands::{name_below, slashed};
use super::GeneratorContext;
use super::LineDir;
use super::context::{join_source_path, reorder_source_inodes};
use super::filters::{find_subslice, has_leading_dot_anchor, join_bytes, trim_start_slashes};

pub(super) use self::entry::SenderAclTable;
#[cfg(all(
    feature = "acl",
    any(target_os = "linux", target_os = "macos", target_os = "freebsd")
))]
pub(super) use self::entry::implied_acls;
#[cfg(all(unix, test))]
pub(super) use self::entry::rdev_to_major_minor;
pub(in crate::generator) use self::walk::SourceOutcome;

/// Marks a directory entry as an implied parent directory on the wire.
///
/// upstream: flist.c:2544 - `send_implied_dirs()` sets each implied parent's
/// flags to `(flags | FLAG_IMPLIED_DIR) & ~(FLAG_TOP_DIR | FLAG_CONTENT_DIR)`,
/// clearing CONTENT_DIR so the receiver does NOT scan the dir for `--delete`.
/// upstream: flist.c:2747 - the `--files-from`/`--relative` transfer-root `.`
/// is sent the same way (`& ~FLAG_CONTENT_DIR`). At encode time (flist.c:756)
/// a dir with FLAG_IMPLIED_DIR and no FLAG_CONTENT_DIR serializes as
/// `XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR`, which the receiver decodes back to
/// FLAG_IMPLIED_DIR (flist.c:1504-1507) - never FLAG_CONTENT_DIR. In oc's flat
/// encoding that wire pair is `top_dir = true` + `content_dir = false`. Below
/// protocol 30 the writer sends neither bit for it (`calculate_basic_flags()`
/// in write/xflags.rs). A real content dir keeps `content_dir = true`.
///
/// Marking implied parents as content dirs (the old default) makes a real
/// upstream receiver scan them for `--delete` and over-delete stale files
/// upstream preserves (data loss).
fn mark_implied_dir(entry: &mut FileEntry) {
    entry.set_top_dir(true);
    entry.set_content_dir(false);
}

/// What became of the implied parents of a `--files-from` line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::generator) enum LineParents {
    /// All of them are in the list.
    Sent,
    /// One could not be sent, and was reported.
    Failed,
    /// One is no directory any more. Nothing was reported.
    NotADirectory,
}

/// The parents of the last `--files-from` line that looked at any.
#[derive(Debug, Eq, PartialEq)]
pub(in crate::generator) struct LastParent {
    base: PathBuf,
    dir: PathBuf,
    /// How many of them, from the top, are in the list.
    pub(in crate::generator) sent: usize,
}

impl GeneratorContext {
    /// Builds the file list from the specified paths.
    ///
    /// This walks the filesystem starting from each path in the arguments
    /// and builds a sorted file list for transmission.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2827` - `send_file_list()` - Main file list builder
    /// - `flist.c:1744` - `send_file_entry()` - Per-file encoding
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

        // upstream: flist.c:2516 - pre-allocate FLIST_START pointer slots
        const FLIST_START: usize = 4096;
        self.file_list.reserve(FLIST_START);
        self.source_bases.reserve(FLIST_START);

        let relative_paths = self.config.flags.relative;
        // upstream: clientserver.c:1099 - `change_dir(module_chdir, CD_NORMAL)`
        // puts a daemon server's `curr_dir` at the module root before a single
        // positional is read, and `glob_expand_module()` (util1.c:1017) plus
        // `sanitize_path(NULL, argv[i], "", 0, ..)` (options.c:2885) hand the
        // sender module-RELATIVE positionals. oc-rsync never `chdir()`s and
        // resolves each positional to an absolute on-disk path instead, so the
        // module root is the base `--relative` must name against. Without it the
        // walk base is `/` and the daemon's real filesystem prefix goes out on
        // the wire as the transmitted name.
        let daemon_module_root = self
            .config
            .connection
            .served_module_root()
            .map(|root| fast_io::plain_path(root).into_owned());
        // upstream: flist.c:send_implied_dirs() - every parent directory of a
        // --relative source must be present in the file list so the receiver
        // can find it via flist_find_name() (generator.c:2080). We track
        // emitted ancestors across sources to avoid duplicate entries.
        let mut implied_ancestors: HashSet<PathBuf> = HashSet::new();
        // upstream: flist.c:2968 - a positional operand whose transmitted name
        // begins with a bare `./` sets `implied_dot_dir`, which fires the
        // synthetic `.` transfer-root emission below (once per build).
        let mut implied_dot_dir = false;
        for base_path in base_paths {
            // upstream: flist.c:2904-2905 - operands are sanitized only while
            // `sanitize_paths` is on. In a module whose root is `/`, as in a
            // plain chroot, they keep the `/` after the module name, and
            // `/./d/./f` is split in front of `d` (clientserver.c:963-964,
            // :1107-1108).
            let module_operand = if relative_paths && self.config.sanitize_paths {
                daemon_module_root
                    .as_deref()
                    .and_then(|root| split_module_operand(base_path, root))
            } else {
                None
            };
            let base_path = module_operand.as_ref().unwrap_or(base_path);
            // upstream: flist.c:2938-2949 - non-relative mode splits each
            // positional on the LAST `/`: `dir = strrchr(fbuf, '/')` becomes
            // the parent and `fn` becomes the basename, then `chdir(dir)`
            // walks `fn`. This makes the wire-side relative names carry the
            // source basename (e.g. `foo` and `foo/one` for source
            // `<mod>/foo`) instead of the post-strip-prefix names (which
            // would be empty for the source dir and `one` for its child,
            // mismatching upstream's wire output and tripping the
            // receiver's `rejecting unrequested file-list name` check).
            // upstream: flist.c:2951 - --relative additionally honours the
            // `/./` anchor and emits implied parent directories.
            let (base, path) = if relative_paths {
                self.rooted_names =
                    relative_name_is_rooted(base_path, daemon_module_root.as_deref());
                relative_walk_base(base_path, daemon_module_root.as_deref())
            } else {
                non_relative_walk_base(base_path)
            };
            if self.refuses_hidden_operand_dir(&base) {
                continue;
            }
            // upstream: flist.c:3002-3009 - a non-relative DOTDIR operand's
            // `dir` half is entered before anything is stat'd, so a failure
            // here preempts `link_stat` and the `--missing-args` handling.
            if !relative_paths
                && let Some((dir, error)) =
                    engine::local_copy::operand_change_dir_failure(base_path)
            {
                self.report_change_dir_failure(&dir, &error, None);
                continue;
            }
            let (base, path) = self.open_literally(base, path)?;
            // upstream: flist.c:2917-2985 - `name_type` is a SEPARATE local
            // from `fbuf`. It is decided from the operand as typed and then
            // survives the normalisation that strips the marker out of the
            // transmitted name, which is why the follow at flist.c:3030 still
            // fires for a `--relative` operand whose name is now marker-free.
            // Read it from the raw operand for exactly that reason.
            //
            // The trailing-`..` DOTDIR spelling (flist.c:2923-2930) is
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
            // upstream: flist.c:3016-3020 - the first operand whose relative
            // name begins with a bare `./` sends the synthetic `.` once its
            // containing directory is entered, ahead of the operand's own
            // link_stat. It is dropped when directories are not transferred
            // (send_file1(), flist.c:3019 "skipping directory .").
            if relative_paths && !implied_dot_dir && operand_sets_implied_dot(base_path) {
                implied_dot_dir = true;
                self.emit_implied_dot_dir()?;
            }
            let operand_start = self.file_list.len();
            // upstream: flist.c:2579-2599 - pre-stat each top-level source and
            // apply missing_args handling. Separates "source never existed" from
            // "source vanished during recursive walk".
            match self.try_walk_source_entry(&base, &path, name_type)? {
                SourceOutcome::Skipped => continue,
                SourceOutcome::Missing | SourceOutcome::Walked => {}
            }
            let walked = self.file_list.len() - operand_start;
            // upstream: flist.c:2857 - `if (relative_paths &&
            // protocol_version >= 30) implied_dirs = 1;` forces the sender to
            // emit flagged implied parent dirs at protocol >= 30 regardless of
            // --no-implied-dirs. At protocol < 30 the flag is honoured
            // (flist.c:3081 `else if (implied_dirs && ...)`), so
            // --no-implied-dirs omits the implied parents from the flist and the
            // receiver recreates them via make_path (generator.c:2096) without
            // their source metadata. Mirror both: emit when implied dirs are on
            // OR the protocol forces them.
            //
            // upstream: flist.c:3070-3085 - send_implied_dirs() runs before the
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

        // upstream: flist.c:1908-1932 send_file1() - drop entries whose names
        // cannot be strictly transcoded under --iconv before ndx assignment and
        // INC_RECURSE segmentation, so sender/receiver ndx values stay aligned.
        self.drop_unconvertible_entries();

        self.sort_and_clean_file_list();

        // upstream: flist.c:845-852 - numbered in send order. Under INC_RECURSE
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
    /// (`flist.c:2951-2964`). The `base_dir` argument is the source argument
    /// shared by entries without a `/./` anchor and, in `--relative` mode with
    /// a leading `./` anchor, roots the implied transfer-root `.` entry.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2842-2867` - `change_dir(argv[0])` then read relative filenames
    /// - `flist.c:2951-2964` - per-entry `/./` anchor split
    /// - `flist.c:2936-2987` - `implied_dot_dir` gates the transfer-root `.`
    ///   emission via `send_file_name(".", ..., FLAG_IMPLIED_DIR & ~FLAG_CONTENT_DIR, ...)`
    pub fn build_file_list_with_base(
        &mut self,
        base_dir: &Path,
        entries: &[super::filters::FilesFromEntry],
    ) -> io::Result<usize> {
        self.timing.flist_build_start = Some(Instant::now());

        self.clear_file_list();
        let (base_dir, entries, outside) = self.open_list_literally(base_dir, entries)?;
        let (base_dir, entries) = (&*base_dir, &*entries);
        // upstream: flist.c:2876-2880 - the source argument is entered even
        // when the list names nothing.
        if let Err(error) = self.enter_files_from_base(base_dir) {
            let dir = slashed(self.shown(base_dir));
            let fname = crate::full_fname::full_fname_operand(&dir, self.full_fname_paths());
            return Err(super::FilesFromBaseError::into_io(fname, error));
        }

        // --files-from always uses the eager whole-tree build; the lazy producer
        // covers only single-source `-r` transfers.
        self.lazy_producer_active = false;

        const FLIST_START: usize = 4096;
        self.file_list.reserve(FLIST_START);
        self.source_bases.reserve(FLIST_START);

        let (dir_failures, mut entered_dirs) =
            self.enter_files_from_dirs(base_dir, entries, &outside);

        // upstream: flist.c:3069-3085 - send_implied_dirs() runs once the line
        // has passed every check at :3030-3064 and been remembered at
        // :3065-3067, so a line that is missing, hidden by the daemon or
        // excluded sends no parent. The line is stat'd before its parents,
        // which is why they are emitted after its walk and rotated ahead of
        // it.
        //
        // upstream: flist.c:2545 - `filter_list.head = filter_list.tail = NULL;
        // /* Don't filter implied dirs. */`. The parents are stat'd and pushed
        // here directly, never through the filter chain, so an `--exclude`
        // matching one cannot drop it and orphan its child (a real upstream
        // receiver aborts with "ABORTING due to invalid path from sender",
        // flist.c:3331 exit 4 under inc-recurse, generator.c:2093 exit 2
        // without it).
        //
        // upstream: options.c:2584-2585 - `if (!relative_paths) implied_dirs
        // = 0;`, and flist.c:2857 forces implied dirs at protocol >= 30, so
        // this is the same gate as the positional path's.
        let send_implied_dirs = self.config.flags.relative
            && (!self.config.flags.no_implied_dirs || self.protocol.as_u8() >= 30);
        let mut last_parent = None;
        let mut implied_dot_dir = false;

        // Walk each listed file using its own per-entry base so that the
        // wire-side relative name reflects the `/./` anchor split (e.g.
        // `from/./dir/subdir` transmits as `dir/subdir`, not
        // `from/dir/subdir`).
        for (index, entry) in entries.iter().enumerate() {
            if outside.binary_search(&index).is_ok() {
                // ENOENT, and ERROR_FILE_NOT_FOUND on Windows.
                let missing = io::Error::from_raw_os_error(2);
                self.report_files_from_refusal(&entry.path, &missing);
                continue;
            }
            // upstream: flist.c:3004-3009 - a line whose directory part
            // cannot be entered goes to bad_path before its name is stat'd.
            if let Some(error) = dir_failures.get(&index) {
                let dir = slashed(self.shown(&entry.base)).into_owned();
                self.report_change_dir_failure(&dir, error, Some(base_dir));
                continue;
            }
            // upstream: flist.c:2968-2969, :3017-3020 - the first
            // `--relative` name with a leading `./` whose directory can be
            // entered sends the transfer-root `.`, with that directory's
            // attributes and ahead of its own entry. A `.` an earlier line
            // sent stays first, and the receiver keeps the first of the two.
            if self.config.flags.relative && entry.implied_dot && !implied_dot_dir {
                implied_dot_dir = true;
                self.emit_files_from_implied_dot(&entry.base, entered_dirs.get(&index))?;
            }
            // upstream: flist.c:3090-3105 - every line that passes is sent,
            // with its contents when it asks for them, whether or not an
            // earlier line already sent the same directory. The receiver
            // merges the duplicates in `flist_sort_and_clean()`
            // (flist.c:3662-3665, oc: `flist::sort::resolve_duplicate`).
            if entry.path == entry.base {
                self.files_from_dir_metadata = entered_dirs.remove(&index);
            }
            let line_start = self.file_list.len();
            // upstream: flist.c:3030-3064 - stat, daemon hide, missing_args,
            // exclusion. options.c:2767-2768 - `if (files_from) { ... if
            // (xfer_dirs < 0) xfer_dirs = 1; }`: a --files-from run always
            // transfers directories, so the flist.c:3061-3064 skip is inert
            // here.
            match self.walk_source_entry(&entry.base, &entry.path, true, entry.name_type, false)? {
                SourceOutcome::Skipped => continue,
                SourceOutcome::Missing | SourceOutcome::Walked => {}
            }
            if send_implied_dirs {
                self.put_parents_ahead_of_line(entry, line_start, &mut last_parent)?;
            }
        }

        // upstream: flist.c:2137-2165 send_file1() - drop entries whose names
        // cannot be strictly transcoded under --iconv before ndx assignment and
        // INC_RECURSE segmentation, so sender/receiver ndx values stay aligned.
        // The --files-from build path runs send_file_name() per source exactly
        // like the recursive walk, so the same strict drop applies here.
        self.drop_unconvertible_entries();

        self.sort_and_clean_file_list();

        // upstream: flist.c:845-852 - numbered in send order. Under INC_RECURSE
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

    /// Sends the transfer-root `.` that a `--files-from` name with a leading
    /// `./` implies.
    ///
    /// `dir` is the directory the name is relative to and `entered` its stat of
    /// `.` when the line has a directory part of its own. A `.` that may not be
    /// looked at is reported and not sent. The entry is
    /// an implied parent: FLAG_IMPLIED_DIR without FLAG_CONTENT_DIR, which oc
    /// holds as a top directory without content, so it does not scope
    /// `--delete` over the destination root. A list without such a name sends
    /// no `.` at all.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3017-3020` - `send_file_name(f, flist, ".", NULL, (flags |
    ///   FLAG_IMPLIED_DIR) & ~FLAG_CONTENT_DIR, ALL_FILTERS)`
    fn emit_files_from_implied_dot(
        &mut self,
        dir: &Path,
        entered: Option<&io::Result<EntryMetadata>>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        let held = match entered {
            None => self
                .files_from_base
                .as_deref()
                .map(fast_io::FilesFromBase::dot_metadata),
            Some(_) => None,
        };
        #[cfg(not(unix))]
        let held: Option<io::Result<EntryMetadata>> = None;
        // upstream: flist.c:1756 - make_file()'s own stat of `.`.
        if let Some(Err(error)) = entered.or(held.as_ref()) {
            self.report_dot_stat_error("readlink_stat(", dir, error);
            return Ok(());
        }
        let metadata = match entered.or(held.as_ref()) {
            Some(Ok(metadata)) => Some(metadata.clone()),
            _ => std::fs::symlink_metadata(dir).map(EntryMetadata::from).ok(),
        };
        if let Some(metadata) = metadata
            && metadata.is_dir()
        {
            match self.create_entry(dir, PathBuf::from("."), &metadata, 0) {
                Ok(mut dot_entry) => {
                    mark_implied_dir(&mut dot_entry);
                    self.push_file_item(dot_entry, dir.to_path_buf());
                }
                Err(e) if self.report_acl_drop(&e, false) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Enters the directory part of every `--files-from` line that has one.
    ///
    /// Returns the lines whose directory could not be entered, with the
    /// error, and the stat of `.` in the entered directory for each line that
    /// sends that directory itself: a dot-dir name or the line that emits the
    /// implied root `.`. A directory entered successfully is remembered for
    /// the next line naming the same directory; a failure is retried, and
    /// reported, for every line naming it. The lines in `outside` do not lie
    /// below the source directory and are not opened.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3004-3009` - `change_pathname(NULL, dir, -dirlen)` unless
    ///   `dir` equals `lastdir`; failure goes to `bad_path`
    /// - `flist.c:678-719` `change_pathname()`
    fn enter_files_from_dirs(
        &mut self,
        base_dir: &Path,
        entries: &[super::filters::FilesFromEntry],
        outside: &[usize],
    ) -> (
        HashMap<usize, io::Error>,
        HashMap<usize, io::Result<EntryMetadata>>,
    ) {
        let mut failures = HashMap::new();
        let mut entered = HashMap::new();
        let mut lastdir: Option<(&Path, LineDir)> = None;
        for (index, entry) in entries.iter().enumerate() {
            if entry.base == base_dir || outside.binary_search(&index).is_ok() {
                continue;
            }
            if !matches!(&lastdir, Some((dir, _)) if *dir == entry.base) {
                match self.enter_files_from_dir(&entry.base) {
                    Ok(dir) => lastdir = Some((&entry.base, dir)),
                    Err(error) => {
                        failures.insert(index, error);
                        continue;
                    }
                }
            }
            if let Some((_, dir)) = &lastdir
                && (entry.path == entry.base || entry.implied_dot)
            {
                entered.insert(index, dir.dot());
            }
        }
        (failures, entered)
    }

    /// Sorts the built list into NDX order and, under INC_RECURSE, cleans it,
    /// keeping its parallel columns aligned with it.
    ///
    /// The list arrives in send order, so the sort's permutation is the send
    /// position of every entry.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3162` - `flist_sort_and_clean(flist, 0)` runs after the
    ///   entries are written.
    /// - `flist.c:3906` - `--qsort` sorts unstably; below protocol 29 a
    ///   directory sorts as a plain item.
    /// - `flist.c:3377-3388` - a non-incremental sender skips the clean pass and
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
        reorder_source_inodes(&mut self.source_inodes, 0, &self.send_positions);
    }

    /// Sends the parents of the line whose entries start at `line_start`, ahead
    /// of them.
    ///
    /// When a parent cannot be sent, the line's own entries are dropped too: a
    /// receiver aborts the whole transfer on a name whose parent is not in the
    /// list. The next line looks at that parent afresh.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2613-2614`, `:3077-3078` - under INC_RECURSE the line is sent
    ///   from its parent's list, so without that parent it is not sent
    /// - `flist.c:1731-1756` `make_file()` - without INC_RECURSE a file is
    ///   looked at once more after its parents, which is where the second
    ///   message comes from. A directory is not (`:1710-1719`).
    ///
    /// - `flist.c:3044-3048`, `:1710-1719`, `generator.c:2087-2092` - without
    ///   INC_RECURSE a name to delete (`--delete-missing-args`) is sent whether
    ///   its parents are there or not, and the receiver accepts it
    ///
    /// Without INC_RECURSE rsync 3.5.2 sends any other line that it can still
    /// look at, or that is a directory, without the parent, and the receiver
    /// aborts with exit 2. That failure is not copied.
    pub(in crate::generator) fn put_parents_ahead_of_line(
        &mut self,
        entry: &super::filters::FilesFromEntry,
        line_start: usize,
        last_parent: &mut Option<LastParent>,
    ) -> io::Result<()> {
        let walked = self.file_list.len() - line_start;
        let to_delete = self
            .file_list
            .get(line_start)
            .is_some_and(|line| line.mode() == 0);
        let without_parents = to_delete && !self.inc_recurse();
        let parents = self.emit_files_from_parents(entry, without_parents, last_parent)?;
        self.move_tail_ahead_of(line_start, walked);
        if parents == LineParents::Sent || (without_parents && parents == LineParents::Failed) {
            return Ok(());
        }
        self.report_line_without_parent(entry, parents);
        self.truncate_file_list(self.file_list.len() - walked);
        Ok(())
    }

    /// Reports a `--files-from` line that is dropped for want of a parent.
    ///
    /// A line below something that is no directory is reported with that cause
    /// and not looked at again: the directory may be back by now, and the line
    /// would be missing without a message. A failed parent has its own message;
    /// without INC_RECURSE the line adds the one of its second look.
    pub(in crate::generator) fn report_line_without_parent(
        &mut self,
        entry: &super::filters::FilesFromEntry,
        parents: LineParents,
    ) {
        let error = if parents == LineParents::NotADirectory {
            #[cfg(unix)]
            let error = io::Error::from_raw_os_error(fast_io::errno::ENOTDIR);
            #[cfg(not(unix))]
            let error = io::Error::from(io::ErrorKind::NotADirectory);
            error
        } else if self.inc_recurse() {
            return;
        } else {
            let follow = entry.name_type.follows_symlink();
            match self.resolve_symlink_metadata(&entry.path, &entry.base, follow) {
                Ok(_) => return,
                Err(error) => error,
            }
        };
        self.report_child_stat_error(&entry.path, &error, false);
    }

    /// Sends the implied parent directories of a `--files-from` line that
    /// passed its checks, except those shared with the previous line that
    /// sent any.
    ///
    /// One that is no directory, or that fails, is not sent, and neither is any
    /// parent below it.
    ///
    /// `last_parent` is that previous line's base and parent directory. A
    /// parent sent for an older line goes out again, and the receiver merges
    /// the duplicates in `flist_sort_and_clean()`. A parent that could not be
    /// sent is shared only by a line that goes out `without_parents`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2532-2617` `send_implied_dirs()` - sets FLAG_IMPLIED_DIR
    ///   and clears FLAG_TOP_DIR and FLAG_CONTENT_DIR (:2544), clears the
    ///   filter list (:2545), sets `copy_links = xfer_dirs = 1` (:2583) so each
    ///   component is stat'd following symlinks, and sends each component with
    ///   ALL_FILTERS (:2589, :2596)
    pub(in crate::generator) fn emit_files_from_parents(
        &mut self,
        entry: &super::filters::FilesFromEntry,
        without_parents: bool,
        last_parent: &mut Option<LastParent>,
    ) -> io::Result<LineParents> {
        let Some(parent) = entry
            .path
            .strip_prefix(&entry.base)
            .ok()
            .and_then(Path::parent)
            .filter(|parent| !parent.as_os_str().is_empty())
        else {
            return Ok(LineParents::Sent);
        };
        let depth = parent.components().count();
        let listed = last_parent.as_ref().map_or(0, |last| last.sent);
        let shared = match self.shared_parent_depth(last_parent.as_ref(), &entry.base, parent) {
            Some(shared) => shared.min(listed),
            None if without_parents || depth <= listed => return Ok(LineParents::Sent),
            None => listed,
        };
        let mut parents = LineParents::Sent;
        let last = last_parent.insert(LastParent {
            base: entry.base.clone(),
            dir: parent.to_path_buf(),
            sent: shared,
        });
        let mut ancestor = PathBuf::new();
        for (depth, component) in parent.components().enumerate() {
            ancestor.push(component);
            if depth < shared {
                continue;
            }
            let full = entry.base.join(&ancestor);
            // Only a hidden name under --delete-missing-args gets here with a
            // hidden parent. Neither that parent nor one below it is looked at.
            if self.module_hides_dir(&full) {
                break;
            }
            // upstream: flist.c:2583 - the stat follows symlinks, so a
            // symlinked ancestor is sent as the directory it points to; an
            // upstream receiver rejects `link/file` without `link` (flist.c:3320,
            // exit 4). flist.c:2578-2582 keeps the ownership walk on for it, so
            // a parent outside the confinement root is not sent.
            #[cfg(unix)]
            let stat = match self.files_from_base.as_deref() {
                Some(base) => base.symlink_metadata(&full, true),
                None => std::fs::metadata(&full).map(EntryMetadata::from),
            };
            #[cfg(not(unix))]
            let stat = std::fs::metadata(&full).map(EntryMetadata::from);
            let meta = match stat {
                Ok(m) if m.is_dir() => m,
                // upstream: flist.c:2597-2599 - under INC_RECURSE a parent that
                // is no directory drops the line. rsync 3.5.2 sends the entry in
                // its place, which nobody listed: a pull then ends with exit 4.
                // That is not copied; the caller reports the line instead.
                Ok(_) => {
                    parents = LineParents::NotADirectory;
                    break;
                }
                Err(error) => {
                    self.report_child_stat_error(&full, &error, true);
                    parents = LineParents::Failed;
                    if self.inc_recurse() {
                        break;
                    }
                    continue;
                }
            };
            if parents != LineParents::Sent {
                continue;
            }
            // upstream: flist.c:2589 - implied dirs are sent with ALL_FILTERS (2).
            let name = name_below(&entry.base, &full).into_owned();
            let mut file_entry = match self.create_entry(&full, name, &meta, 2) {
                Ok(file_entry) => file_entry,
                Err(error) => {
                    self.report_entry_error(&full, error, false)?;
                    parents = LineParents::Failed;
                    if self.inc_recurse() {
                        break;
                    }
                    continue;
                }
            };
            // upstream: flist.c:2544 - implied parents clear FLAG_CONTENT_DIR so
            // a real upstream receiver does not scan them for --delete.
            mark_implied_dir(&mut file_entry);
            self.push_file_item(file_entry, full);
            last.sent += 1;
        }
        Ok(parents)
    }

    /// Drops every entry from `len` on, keeping the parallel columns aligned.
    fn truncate_file_list(&mut self, len: usize) {
        self.file_list.as_mut_vec().truncate(len);
        self.source_bases.truncate(len);
        if self.tracks_source_inodes() {
            self.source_inodes.truncate(len);
        }
    }

    /// How many leading components of `parent` the previous line's parent
    /// directory already covers, or `None` when it covers all of them.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2547-2553` - under INC_RECURSE a parent is reused only from
    ///   the same `pathname`
    /// - `flist.c:2554-2571` - otherwise names alone are compared, and a
    ///   component counts as shared only when both paths go on below it, so
    ///   `d/sub` after `d` sends `d` again
    fn shared_parent_depth(
        &self,
        last: Option<&LastParent>,
        base: &Path,
        parent: &Path,
    ) -> Option<usize> {
        let Some(last) = last else {
            return Some(0);
        };
        if self.inc_recurse() && last.base != base {
            return Some(0);
        }
        let common = parent
            .components()
            .zip(last.dir.components())
            .take_while(|(a, b)| a == b)
            .count();
        if common == parent.components().count() {
            return None;
        }
        if self.inc_recurse() {
            return Some(common);
        }
        Some(common.min(last.dir.components().count() - 1))
    }

    /// Moves the last `tail` entries ahead of the `len` entries before them,
    /// which start at `start`, keeping the parallel columns
    /// aligned.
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
        if self.tracks_source_inodes() {
            self.source_inodes[start..].rotate_right(tail);
        }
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
    /// - `flist.c:3017-3019` - `send_file_name(".", ..., (flags |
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
            // upstream: flist.c:3094 - the implied dot dir is sent with
            // NO_FILTERS (0).
            match self.create_entry(dot_root, PathBuf::from("."), &meta, 0) {
                Ok(mut dot_entry) => {
                    mark_implied_dir(&mut dot_entry);
                    self.push_file_item(dot_entry, dot_root.to_path_buf());
                }
                Err(e) if self.report_acl_drop(&e, false) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Emits a directory entry for every implied ancestor of a `--relative`
    /// source path between `base` and `path`.
    ///
    /// Without inc-recurse, upstream rsync requires every parent directory of
    /// a relative source to be present in the file list so the receiver's
    /// `flist_find_name()` lookup at `generator.c:2080` succeeds. This walks
    /// from the path closest to `base` down to the source itself (exclusive),
    /// stat-ing each ancestor and recording it once via `implied_seen` to
    /// deduplicate across multiple source arguments.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2486-2565` - `send_implied_dirs()`
    /// - `generator.c:2067-2082` - parent dir presence check
    fn emit_implied_parents(
        &mut self,
        base: &Path,
        path: &Path,
        implied_seen: &mut HashSet<PathBuf>,
    ) -> io::Result<()> {
        let relative = name_below(base, path);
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
            let full = join_source_path(base, &relative_ancestor);
            if self.module_hides_dir(&full) {
                break;
            }
            // upstream: flist.c:2287 - `copy_links = 1` is set before
            // emitting implied parents, so stat() follows symlinks. On
            // macOS /var is a symlink to /private/var; using
            // symlink_metadata would skip it (is_dir() false for a
            // symlink), breaking the ancestor chain.
            let meta = match std::fs::metadata(&full).map(EntryMetadata::from) {
                Ok(m) if m.is_dir() => m,
                Ok(_) => continue,
                // upstream: flist.c:2584-2593 send_implied_dirs() sends each
                // parent through send_file_name() -> make_file(), which reports
                // a failed stat (flist.c:1731-1756) with copy_links forced on
                // (flist.c:2581): `file has vanished` and IOERR_VANISHED for
                // ENOENT.
                Err(e) => {
                    self.report_child_stat_error(&full, &e, true);
                    continue;
                }
            };
            // upstream: flist.c:2704 - implied dirs are sent with ALL_FILTERS (2).
            match self.create_entry(&full, relative_ancestor, &meta, 2) {
                Ok(mut entry) => {
                    // upstream: flist.c:2544 - implied parents clear
                    // FLAG_CONTENT_DIR so a real upstream receiver does not
                    // scan them for --delete.
                    mark_implied_dir(&mut entry);
                    self.push_file_item(entry, full);
                }
                Err(e) => {
                    self.report_acl_drop(&e, false);
                }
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
/// - `flist.c:2917-2922` - a trailing slash sets `DOTDIR_NAME`.
/// - `flist.c:2932` - a trailing `/.` sets it too.
/// - `flist.c:3030` - `link_stat(fbuf, &st, copy_dirlinks ||
///   name_type != NORMAL_NAME)`; the second disjunct is this marker.
pub(super) fn operand_has_dotdir_marker(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes == b"." || bytes.ends_with(b"/") || bytes.ends_with(b"/.")
}

/// Upstream's `name_type` for a source operand or `--files-from` line
/// (`flist.c:121-123`).
///
/// It is decided once from the name as given and kept after the transmitted
/// name has lost its marker, so the walk never re-derives it from a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameType {
    /// `NORMAL_NAME`.
    Normal,
    /// `SLASH_ENDING_NAME`: a `--relative` name that ended in `/`
    /// (`flist.c:2980-2985`).
    SlashEnding,
    /// `DOTDIR_NAME`: `.`, or a name ending in `/` or `/.`
    /// (`flist.c:2912-2933`, `:2973-2983`).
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
    /// `copy_dirlinks || name_type != NORMAL_NAME` (`flist.c:3030`).
    pub fn follows_symlink(self) -> bool {
        self != Self::Normal
    }

    /// Whether a directory is listed with its contents without `-r`:
    /// upstream's `xfer_dirs && name_type != NORMAL_NAME` (`flist.c:3090`).
    pub fn lists_contents(self) -> bool {
        self != Self::Normal
    }

    /// Whether the name is exempt from the exclude checks: upstream's
    /// `name_type != DOTDIR_NAME` guards at `flist.c:3031` and `:3051-3054`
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
/// so the last-`/` split at `flist.c:2938-2949` cuts `src/../.` into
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
/// `flist.c:2909-2911` short-circuits the whole marker chain to `NORMAL_NAME`
/// when `relative_paths` is set; a `..` in the ACTIVE part of a `--relative`
/// operand is rejected instead, at `flist.c:2986-2995`. The scoping is
/// structural: the sole caller is [`non_relative_walk_base`], which IS the
/// `else` arm of that same test (`flist.c:2938` `if (!relative_paths)`).
///
/// # Upstream Reference
///
/// - `flist.c:2923-2930` - the append and `DOTDIR_NAME`.
/// - `flist.c:2909-2911` - the `--relative` short-circuit above it.
/// - `flist.c:2986-2995` - the `--relative` `..` rejection.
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
/// the active part of a relative path at `flist.c:2986-2996`). It is also the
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
/// - `flist.c:2970` - `len = clean_fname(fn, CFN_KEEP_TRAILING_SLASH
///   | CFN_DROP_TRAILING_DOT_DIR);`
/// - `flist.c:2979-2985` - `else if (fn[len-1] == '/') { fn[--len] =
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
/// Mirrors upstream rsync's `--relative` handling in `flist.c:2951-2984`:
///
/// - When the path contains `/./`, everything before the anchor becomes the
///   base (treated as `dir` upstream) and everything after becomes the
///   transmitted relative name.
/// - Without an anchor, the entire path is the relative name. Absolute paths
///   keep their root; the receiver strips the leading `/` post-sort
///   (`flist.c:3417-3430`). Relative paths use `.` as the base so
///   `strip_prefix` yields the original path verbatim.
///
/// The returned `base` is what `walk_path` strips from each child path to
/// compute its wire-side relative name.
///
/// # The daemon module root
///
/// `module_root` is upstream's `module_dir`, present only in a daemon server
/// process that has selected a module. Upstream's sender never sees an
/// absolute operand there: `glob_expand_module()` (`util1.c:1017`) strips the
/// `MODULE/` prefix the client sent and `sanitize_path(NULL, argv[i], "", 0,
/// SP_KEEP_DOT_DIRS)` (`options.c:2885`) re-roots whatever is left at the
/// module, so the positional reaching `flist.c:3498` is already
/// module-relative and the `curr_dir` it is named against is the module root
/// the server `chdir()`ed into (`clientserver.c:1099`).
///
/// oc-rsync resolves each positional to an absolute on-disk path instead of
/// `chdir()`ing, so the module root has to be re-supplied here. Without it the
/// no-anchor branch below falls to `base = "/"`, the transmitted name becomes
/// the daemon's own filesystem path, and every `--relative` daemon pull either
/// materialises that path at the client or is refused by the receiver's
/// `rejecting unrequested file-list name` check (`flist.c:1392-1393`).
///
/// The anchor branch needs no such treatment: a `/./` operand, respelled by
/// [`split_module_operand`] where needed, already carries its own base, which
/// is upstream's `dir` half and the directory upstream `change_pathname()`s
/// into (`flist.c:2995`).
fn relative_walk_base(path: &Path, module_root: Option<&Path>) -> (PathBuf, PathBuf) {
    // upstream: flist.c:2951 - `if ((p = strstr(fbuf, "/./")) != NULL)`
    if let Some((head, tail)) = split_at_dot_dir_anchor(path) {
        let rest = trim_start_slashes(tail);
        let base = if head.is_empty() {
            PathBuf::from("/")
        } else {
            join_bytes(Path::new(""), head)
        };
        // upstream: flist.c:2998-3001 - an empty remainder is forced to `.`,
        // which after the `chdir(dir)` IS the base directory. The DOTDIR
        // marker that made it so does not travel in the name; it travels in
        // `name_type`, which the caller reads off the raw operand.
        let full = if rest.is_empty() {
            base.clone()
        } else {
            clean_relative_name(&join_bytes(&base, rest))
        };
        return (base, full);
    }

    // upstream: clientserver.c:1099 - a daemon server serves from the module
    // root, so that root is the `curr_dir` the operand is named against and the
    // transmitted name is the module-relative tail, never the server's path.
    if let Some(root) = module_root
        && path.starts_with(root)
    {
        return (root.to_path_buf(), clean_relative_name(path));
    }

    // upstream: flist.c:2911 - no "/./" anchor: the entire path is the
    // relative name. Use "/" as base for absolute paths (the leading slash is
    // stripped by the receiver per flist.c:3417) and "." for relative paths.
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
/// `*fn == '.' && fn[1] == '/' && fn[2]` (`flist.c:2692-2697`). A bare `.` or
/// `./` (no third byte) does not qualify, matching `has_leading_dot_anchor` on
/// the `--files-from` path.
fn operand_sets_implied_dot(path: &Path) -> bool {
    // upstream: flist.c:2679 - split on the first `/./`; the transmitted name is
    // everything after it (leading slashes skipped). Without a `/./` the whole
    // operand is the name.
    has_leading_dot_anchor(match split_at_dot_dir_anchor(path) {
        Some((_, tail)) => trim_start_slashes(tail),
        None => path.as_os_str().as_encoded_bytes(),
    })
}

/// Whether a `--relative` operand's names are sent with a leading `/`.
///
/// Follows the branch order of [`relative_walk_base`]. A `/./` pivot moves the
/// name past the marker (upstream: flist.c:2951-2961) and a daemon's
/// positional is named against its module root, so neither is rooted. What is
/// left is upstream's `fn = fbuf` (flist.c:2964-2965): the whole operand is
/// the name, and an absolute one keeps its slash. The sender never strips it
/// (flist.c:3162); the receiver does, after its sort (flist.c:3408-3411).
fn relative_name_is_rooted(path: &Path, module_root: Option<&Path>) -> bool {
    path.has_root()
        && split_at_dot_dir_anchor(path).is_none()
        && !module_root.is_some_and(|root| path.starts_with(root))
}

/// Respells a daemon's `--relative` operand that starts with `./` so that its
/// first `/./` is the one upstream splits at.
///
/// Upstream looks for `/./` in the module-relative operand: `./d/./f` enters
/// `d` and sends `f`. Joined to the module root, the leading `./` forms a
/// `/./` of its own, ahead of the operand's. `None` when the operand has no
/// leading `./`, or no `/./` after it; then the joined path splits correctly.
///
/// For operands that upstream sanitizes; the caller checks that.
///
/// # Upstream Reference
///
/// - `util1.c:1017` `glob_expand_module()` - the sender's operands are relative
///   to the module
/// - `flist.c:2951-2958` - the split at the first `/./`, and `clean_fname()`
/// - `flist.c:2904-2905` - `sanitize_path()` strips the leading `/`
fn split_module_operand(path: &Path, module_root: &Path) -> Option<PathBuf> {
    let operand = path_bytes(path)?.strip_prefix(path_bytes(module_root)?)?;
    let operand = trim_start_slashes(operand);
    if !operand.starts_with(b"./") {
        return None;
    }
    let pivot = find_subslice(operand, b"/./")?;
    let mut split = module_root.to_path_buf();
    split.extend(
        join_bytes(Path::new(""), &operand[..pivot])
            .components()
            .filter(|part| !matches!(part, std::path::Component::CurDir)),
    );
    let mut split = split.into_os_string();
    split.push("/./");
    split.push(join_bytes(Path::new(""), &operand[pivot + 3..]));
    Some(split.into())
}

/// Splits a path at its first `/./`, the `--relative` anchor, into the bytes
/// before and after it.
fn split_at_dot_dir_anchor(path: &Path) -> Option<(&[u8], &[u8])> {
    let bytes = path_bytes(path)?;
    let anchor = find_subslice(bytes, b"/./")?;
    Some((&bytes[..anchor], &bytes[anchor + 3..]))
}

/// The bytes of a path that [`join_bytes`] turns back into the same path: all
/// of them on Unix, where a name need not be UTF-8 (upstream: `char *`).
#[cfg(unix)]
fn path_bytes(path: &Path) -> Option<&[u8]> {
    Some(path.as_os_str().as_encoded_bytes())
}

/// The bytes of a path that [`join_bytes`] turns back into the same path:
/// `None` for a name with an unpaired surrogate, which is not UTF-8.
#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Option<&[u8]> {
    path.to_str().map(str::as_bytes)
}

/// Picks the `(base, path)` pair for a non-`--relative` positional, matching
/// upstream `flist.c:2938-2949`: split the path on its LAST `/`, take the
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
    // Upstream's DOTDIR_NAME branch (flist.c:2911-2933) preserves the marker
    // to signal "transfer the contents only". Preserve base == path so
    // `walk_path_with_metadata`'s `relative.is_empty()` branch still emits `.`
    // for the source root. Both spellings of the marker take this branch: a
    // trailing `/.` is DOTDIR just as much as a trailing `/`, and routing it
    // through `Path::parent()` instead would name the entries under the
    // operand's own basename rather than transferring its contents.
    // A trailing `..` is the third DOTDIR spelling (flist.c:2923-2930 appends
    // `/.` to reach exactly this branch). Ungated here because this function IS
    // the `!relative_paths` arm - flist.c:2938 `if (!relative_paths)`.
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

    /// upstream: flist.c:2970-2985 - the `--relative` transmitted name is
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
            // A `/./` anchor splits first (flist.c:2951); the remainder is then
            // normalised the same way.
            ("src/./d/", "src", "src/d"),
            ("src/./d/.", "src", "src/d"),
            // An empty remainder is upstream's `fn = "."` after `chdir(dir)`,
            // which IS the base directory (flist.c:2998-3001).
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
    /// second disjunct of the `link_stat` follow at flist.c:3030 - without it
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
mod split_module_operand_tests {
    use std::path::{Path, PathBuf};

    use super::{relative_walk_base, split_module_operand};

    /// Measured on a rsync 3.5.2 daemon with `-rR`: each operand is sent under
    /// the name in the last column.
    #[test]
    fn splits_a_module_operand_where_upstream_does() {
        for root in ["/srv/mod", "."] {
            for (operand, dir, name) in [
                ("./d/./f", "d", "f"),
                (".//d/./f", "d", "f"),
                ("./t/./d/./f", "t", "d/f"),
                ("././d/./f", "", "d/f"),
                ("./d/./", "d", "."),
                ("./d", "", "d"),
                ("d/./f", "d", "f"),
                ("d/f", "", "d/f"),
            ] {
                let joined = PathBuf::from(format!("{}/{operand}", root.trim_end_matches('/')));
                assert_split(Path::new(root), joined, Path::new(dir), Path::new(name));
            }
        }
    }

    /// Upstream compares bytes, so a name or a module path that is not UTF-8 is
    /// split at the same place.
    #[cfg(unix)]
    #[test]
    fn splits_a_module_operand_that_is_not_utf8() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        type Cell = (&'static [u8], &'static [u8], &'static [u8], &'static [u8]);
        const CELLS: [Cell; 4] = [
            (b"/srv/mod", b"./d\xff/./f", b"d\xff", b"f"),
            (b"/srv/mod", b"./d/./f\xff", b"d", b"f\xff"),
            (b"/srv/m\xff", b"./d/./f", b"d", b"f"),
            (b"/srv/m\xff", b"d\xff/./f\xff", b"d\xff", b"f\xff"),
        ];
        fn path(bytes: &[u8]) -> &Path {
            Path::new(OsStr::from_bytes(bytes))
        }
        for (root, operand, dir, name) in CELLS {
            let joined = path(&[root, b"/", operand].concat()).to_path_buf();
            assert_split(path(root), joined, path(dir), path(name));
        }
    }

    fn assert_split(root: &Path, joined: PathBuf, dir: &Path, name: &Path) {
        let split = split_module_operand(&joined, root).unwrap_or_else(|| joined.clone());
        let (base, path) = relative_walk_base(&split, Some(root));
        let label = format!("{joined:?} below {root:?}: split {split:?}, base {base:?}");
        assert_eq!(base, root.join(dir), "{label}");
        let sent = path
            .strip_prefix(&base)
            .expect("the path is below its base");
        let sent = if sent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            sent
        };
        assert_eq!(sent, name, "{label}");
    }
}

#[cfg(test)]
mod implied_dot_tests {
    use super::operand_sets_implied_dot;
    use std::path::Path;

    /// upstream: flist.c:2696-2697 - `implied_dot_dir` fires for a bare leading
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
