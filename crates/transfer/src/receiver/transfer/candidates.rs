//! File transfer candidate selection.
//!
//! Builds the list of files that need transfer by applying quick-check
//! heuristics, size bounds, failed directory tracking, and parallel stat.
//! Emits metadata-only itemize lines for up-to-date files.
//!
//! # Upstream Reference
//!
//! - `generator.c:recv_generator()` - per-file quick-check and skip logic
//! - `generator.c:1388` - `try_dests_reg()` for reference directory handling
//! - `generator.c:713` - `quick_check_ok()` evaluation order

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use engine::append_gate::append_skips;
use engine::existence_gate::DestinationEntry;
use logging::{debug_gte, debug_log, info_log};
use metadata::{
    AttrsFlags, MetadataOptions, apply_metadata_with_attrs_flags, atime_needs_set,
    metadata_unchanged,
};
use protocol::flist::FileEntry;

use crate::receiver::altdest_copy::AltDestTarget;
#[cfg(unix)]
use crate::receiver::altdest_copy::XattrCopy;
use crate::receiver::directory::FailedDirectories;
#[cfg(any(unix, windows))]
use crate::receiver::directory::obstacle::MakeWayFor;
use crate::receiver::quick_check::{
    BasisTrust, ReferenceOutcome, dest_mtime_newer, dest_type_matches_source, is_hardlink_follower,
    quick_check_matches, reference_stands_in, try_reference_dest,
};
use crate::receiver::stats::{ListOnlyEntry, TransferStats};
use crate::receiver::transfer::Settled;
use crate::receiver::{ReceiverContext, apply_acls_from_receiver_cache};

/// One entry as a `--dry-run` reports it: its flist index and the itemize flags
/// a real run would have carried for it.
///
/// The entry is addressed by index, not borrowed: under INC_RECURSE the echo
/// read that follows each request may append a sub-list segment to the file
/// list (`rsync.c:328-453` `read_ndx_and_attrs`), so a plan must not pin it.
///
/// upstream: `generator.c:664-683` - `itemize()` writes `write_ndx(ndx)` plus
/// the `iflags` shortint for every entry whose flags are significant, so a
/// dry-run plan is exactly "the entries upstream would put on the wire".
pub(in crate::receiver) type DryRunItem = (usize, u32);

/// The itemize seed for a regular file the generator is about to request.
///
/// upstream: `generator.c:2874-2876`
///
/// ```c
/// int iflags = ITEM_TRANSFER;
/// if (always_checksum > 0)
///     iflags |= ITEM_REPORT_CHANGE;
/// ```
///
/// Shared by the live candidate pass and the `--dry-run` planner so `-i` and
/// `-ni` cannot disagree about the `c` glyph.
const fn transfer_seed(always_checksum: bool) -> u32 {
    use crate::generator::ItemFlags;
    if always_checksum {
        ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_REPORT_CHANGE
    } else {
        ItemFlags::ITEM_TRANSFER
    }
}

/// The destination's mtime as `(seconds, nanoseconds)`, the pair upstream's
/// `mtime_differs()` reads out of `stp->st_mtime` / `stp->ST_MTIME_NSEC`
/// (`generator.c:465-470`).
///
/// The nanosecond component only participates when `--modify-window` is
/// negative (`util1.c:1871-1872`), but it has to be carried so that mode works.
/// A destination whose mtime predates the epoch or cannot be read compares as
/// `(0, 0)`, which differs from any real sender mtime and therefore reports the
/// time as changed - the safe direction.
pub(super) fn dest_mtime(meta: &fast_io::EntryMetadata) -> (i64, u32) {
    #[cfg(unix)]
    {
        (meta.mtime(), meta.mtime_nsec() as u32)
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()))
    }
}

/// Reports whether an existing destination has to be removed before a regular
/// file can be written over it.
///
/// Upstream keeps a destination in place only when it is already a regular
/// file, or when `--write-devices` asked for the delta to be written straight
/// into an existing device node. Everything else - a directory, a symlink, a
/// FIFO, a socket, a device without `--write-devices` - is an obstacle that
/// `delete_item()` clears first.
///
/// On Unix the metadata handed in is an `lstat`, so a symlink is an obstacle
/// whether or not it resolves, and the removal acts on the link.
///
/// # Upstream Reference
///
/// - `generator.c:2595` - `if (statret == 0 && !(stype == FT_REG || (write_devices && stype == FT_DEVICE)))`
#[cfg(unix)]
fn dest_blocks_regular_file(meta: &fast_io::EntryMetadata, write_devices: bool) -> bool {
    let file_type = meta.file_type();
    if file_type.is_file() {
        return false;
    }
    !(write_devices && (file_type.is_block_device() || file_type.is_char_device()))
}

/// Windows variant: there is no device node to write through, so anything that
/// is not a regular file is an obstacle.
#[cfg(windows)]
fn dest_blocks_regular_file(meta: &fast_io::EntryMetadata, _write_devices: bool) -> bool {
    !meta.file_type().is_file()
}

/// What the candidate pass decided for one regular file.
#[derive(Clone, Copy)]
enum Decision {
    /// The file is requested from the sender.
    Transfer,
    /// The destination needs no data: the quick check matched, or a
    /// reference directory supplied the file.
    UpToDate,
    /// The file is left alone by a rule that passes a hard-link group on to
    /// its next member. upstream: generator.c:3019 handle_skipped_hlink().
    SkippedHardLink,
    /// An identical `--compare-dest` file stands for it; the name stays absent.
    LeftInReference,
    /// The destination could not be stat'ed. A later member of its hard-link
    /// group is decided as usual, and this one is linked to it.
    StatFailed,
    /// The file is left alone for any other reason.
    Skipped,
}

impl ReceiverContext {
    /// Snapshots every active file-list entry for `--list-only` rendering.
    ///
    /// In list-only mode the receiver issues no per-file NDX request; it simply
    /// captures each entry's metadata so the client can print the upstream
    /// listing line (perms / size / date / name). Every active entry is emitted:
    /// directories (including the root `.`), symlinks, and regular/special files
    /// alike.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:1633` - `list_file_entry()` renders one line per entry
    ///
    /// Covers the flat-index range `range`, for the per-segment INC_RECURSE
    /// walk; concatenating the ranges in order yields the whole-list listing.
    /// Each entry comes with its flat index, which the walk order is keyed on.
    pub(in crate::receiver) fn collect_list_only_entries_in_range(
        &self,
        range: std::ops::Range<usize>,
    ) -> Vec<(usize, ListOnlyEntry)> {
        range
            .clone()
            .zip(self.file_list[range].iter())
            // upstream: generator.c:2018 - implied parents are not listed.
            // upstream: generator.c:3343 - nor are inactive slots.
            .filter(|(_, entry)| entry.is_active() && !self.skips_implied_dir(entry))
            .map(|(idx, entry)| {
                let is_symlink = entry.is_symlink();
                let row = ListOnlyEntry {
                    path: entry.path().clone(),
                    mode: entry.mode(),
                    size: entry.size(),
                    mtime: entry.mtime(),
                    mtime_nsec: entry.mtime_nsec(),
                    // upstream: generator.c list_file_entry() renders F_ATIME(f)
                    // and F_CRTIME(f) when the atimes/crtimes ndx columns are
                    // active. The flist FileEntry carries no crtime nanosecond
                    // component, so crtime_nsec is always 0.
                    atime: entry.atime(),
                    atime_nsec: entry.atime_nsec(),
                    crtime: entry.crtime(),
                    crtime_nsec: 0,
                    // upstream: generator.c:1660 lists `F_SYMLINK(f)`, the target
                    // as recv_file_entry() stored it, munge prefix and
                    // sanitizing included (flist.c:1544-1547, :1576).
                    symlink_target: if is_symlink {
                        self.stored_symlink_target(entry)
                            .map(std::borrow::Cow::into_owned)
                    } else {
                        None
                    },
                    is_symlink,
                };
                (idx, row)
            })
            .collect()
    }

    /// Builds the list of files that need transfer, applying quick-check to skip
    /// unchanged files and respecting size bounds and failed directory tracking.
    ///
    /// For files that are up-to-date (quick-check match), emits a metadata-only
    /// itemize line via MSG_INFO when the daemon has itemize output enabled, and
    /// applies any pending metadata updates (ownership, permissions, timestamps).
    ///
    /// Optimized for the 100K-file no-change scan path: pre-computes config
    /// flags, skips metadata/ACL/xattr work when the corresponding features are
    /// disabled, and avoids per-file allocations where possible.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::receiver) fn build_files_to_transfer<
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        writer: &mut W,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        metadata_opts: &MetadataOptions,
        failed_dirs: Option<&FailedDirectories>,
        metadata_errors: &mut Vec<(PathBuf, String)>,
        stats: &mut TransferStats,
        acl_cache: Option<&crate::disk_commit::LiveAclCache>,
        acl_id_map: Option<&metadata::AclIdMapper>,
    ) -> io::Result<Vec<(usize, PathBuf, u32)>> {
        // Whole-list candidate build (the batch drivers). Delegates to the
        // range-scoped core over the full list, so the batch behaviour is
        // byte-identical (range = 0..len). The per-segment streaming
        // driver calls the core with one segment's range instead.
        self.build_files_to_transfer_in_range(
            0..self.file_list.len(),
            writer,
            dest_dir,
            #[cfg(unix)]
            sandbox,
            metadata_opts,
            failed_dirs,
            metadata_errors,
            stats,
            acl_cache,
            acl_id_map,
        )
    }

    /// Candidate build restricted to the flat-index range `[range.start,
    /// range.end)`; every index in the returned tuples stays a GLOBAL flat
    /// index. The batch path passes `0..file_list.len()` (see
    /// [`build_files_to_transfer`](Self::build_files_to_transfer)); the
    /// per-segment streaming driver passes one segment's range so it can
    /// build and transfer that segment before pulling the next.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::receiver) fn build_files_to_transfer_in_range<
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        range: std::ops::Range<usize>,
        writer: &mut W,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        metadata_opts: &MetadataOptions,
        failed_dirs: Option<&FailedDirectories>,
        metadata_errors: &mut Vec<(PathBuf, String)>,
        stats: &mut TransferStats,
        acl_cache: Option<&crate::disk_commit::LiveAclCache>,
        acl_id_map: Option<&metadata::AclIdMapper>,
    ) -> io::Result<Vec<(usize, PathBuf, u32)>> {
        // upstream: generator.c:2014-2015 - "recv_generator(%s,%d)" emitted at
        // the top of recv_generator() for every file the generator considers
        // (regular files, directories, symlinks, devices, specials). Skipping
        // the loop when the flag is off keeps the hot path allocation-free.
        if debug_gte(logging::DebugFlag::Genr, 1) {
            for flat_idx in range.clone() {
                let entry = &self.file_list[flat_idx];
                if !entry.is_active() {
                    continue;
                }
                let ndx = self.flat_to_wire_ndx(flat_idx);
                debug_log!(
                    Genr,
                    1,
                    "recv_generator({},{})",
                    entry.path().display(),
                    ndx
                );
            }
        }

        // Phase A: Filter candidates (cheap, in-memory checks only).
        // Pre-extract config values to avoid repeated field access in the
        // filter closures at 100K scale.
        let mut daemon_filters = self.daemon_filter_gate(dest_dir)?;
        let min_size = self.config.file_selection.min_file_size;
        let max_size = self.config.file_selection.max_file_size;
        let has_size_bounds = min_size.is_some() || max_size.is_some();
        let append = self.config.flags.append;
        let has_existence_gate =
            self.config.file_selection.existing_only || self.config.file_selection.ignore_existing;
        let verbose_client = self.config.flags.verbose && self.config.connection.client_mode;

        let candidates: Vec<(usize, &FileEntry)> = self.file_list[range.clone()]
            .iter()
            .enumerate()
            .map(|(i, e)| (range.start + i, e))
            .filter(|(_, e)| e.is_file())
            // upstream: hlink.c:313-324 - a follower is decided like any other
            // file once every earlier member of its group has been skipped.
            .filter(|&(idx, e)| {
                !is_hardlink_follower(e) || self.hardlink_follower_stands_in(idx, e)
            })
            .filter_map(|(idx, e)| {
                self.admits_candidate(
                    idx,
                    e,
                    failed_dirs,
                    daemon_filters.as_mut(),
                    &mut *writer,
                    &mut *stats,
                    verbose_client,
                )
                .map(|admitted| admitted.then_some((idx, e)))
                .transpose()
            })
            .collect::<io::Result<_>>()?;

        // upstream: generator.c:2759 - dry_run (!do_xfers) skips stat and data
        // transfer but still builds the candidate list so NDX requests are sent
        // to the sender, which logs each file name for verbose output. List-only
        // also skips the destination stat/quick-check; its caller never issues
        // per-file NDX requests (the list_only branch in `run_pipelined`).
        if self.config.flags.skip_dest_writes() {
            // upstream: generator.c:2872-2873 - dry-run still itemizes with
            // ITEM_TRANSFER; the dry-run loop writes the bare ITEM_TRANSFER
            // attrs over the wire and does not consume this precomputed value.
            return Ok(candidates
                .into_iter()
                .filter(|(_, entry)| {
                    // upstream: generator.c:2165-2220 - the existence gate runs
                    // before the `do_xfers` split, so a dry run plans exactly
                    // the files the real run would request.
                    if has_existence_gate {
                        let file_path = dest_dir.join(entry.path());
                        let dest_meta = fs::metadata(&file_path)
                            .ok()
                            .map(fast_io::EntryMetadata::from);
                        if self.skip_regular_by_existence_gate(
                            writer,
                            entry,
                            dest_dir,
                            &file_path,
                            dest_meta.as_ref(),
                            metadata_opts,
                        ) {
                            return false;
                        }
                    }
                    // upstream: generator.c:2562-2576 - the max/min-size skip
                    // (`goto cleanup`) fires before the `do_xfers` gate, so a
                    // dry run still excludes out-of-range files and emits the
                    // SKIP-gated notice in flist order.
                    !has_size_bounds
                        || !self.emit_size_bound_skip(writer, entry, min_size, max_size)
                })
                .filter(|(_, entry)| !append || !self.dry_run_append_skips(dest_dir, entry))
                .map(|(idx, entry)| {
                    (
                        idx,
                        dest_dir.join(entry.path()),
                        crate::generator::ItemFlags::ITEM_TRANSFER,
                    )
                })
                .collect());
        }

        // upstream: generator.c:731 - the quick-check mtime gate keys on
        // ignore_times alone; -t/--times only governs whether mtime is applied.
        let ignore_times = self.config.flags.ignore_times;
        let size_only = self.config.file_selection.size_only;
        // upstream: generator.c:quick_check_ok() -> same_time() honours the
        // `--modify-window` tolerance for every transfer, not just local copies.
        let modify_window = self.config.file_selection.modify_window;
        let update_only = self.config.flags.update;
        let always_checksum = if self.config.flags.checksum {
            Some(self.get_checksum_algorithm())
        } else {
            None
        };

        // Pre-compute whether itemize emission is active so we skip the
        // per-file method dispatch for the common no-itemize case.
        let emit_itemize = self.should_emit_itemize();

        // upstream: generator.c:2874-2876 - the seed the generator hands to
        // itemize() at `notify_others` is `ITEM_TRANSFER`, plus
        // `ITEM_REPORT_CHANGE` whenever `always_checksum > 0`. Under
        // `--checksum` every transferred file therefore carries the position-2
        // `c` glyph, because the checksum - not the mtime - is what decided the
        // file changed.
        let transfer_seed = transfer_seed(always_checksum.is_some());

        // Pre-compute whether ACLs and xattrs are enabled. When disabled
        // (the common case), the per-file function call overhead is avoided
        // entirely in the no-change path. At 100K files this eliminates
        // 100K-200K function calls that would each immediately return None/Ok.
        let has_acls = acl_cache.is_some() && self.config.flags.acls;
        let has_reference_dirs = !self.config.reference_directories.is_empty();

        // Phase B: Parallel stat - preserve PathBufs for reuse in Phase C and
        // the pipeline loop, avoiding a second dest_dir.join() per file.
        let stat_paths: Vec<(usize, PathBuf)> = candidates
            .iter()
            .map(|&(idx, entry)| (idx, dest_dir.join(entry.path())))
            .collect();

        // A held destination answers every stat beneath the pinned root
        // through its held parent, one directory at a time, as upstream's
        // do_stat_at() does through held_dfd_for() (syscall.c:4416-4433).
        //
        // upstream: generator.c:2153 gen_entry_stat(.., keep_dirlinks && is_dir)
        // reaches link_stat_at() (flist.c:557) or link_stat() (flist.c:533-545)
        // - a file's destination is lstat'd (do_recv() zeroes copy_links,
        // main.c:1082), so a symlink in its place is seen as one and removed
        // below (generator.c:2595-2623) instead of being followed by the
        // alt-dest copy or link.
        #[cfg(unix)]
        let anchored = sandbox.map(|sandbox| {
            stat_paths
                .iter()
                .map(|(idx, file_path)| {
                    let meta = super::super::directory::dest_lstat(
                        Some(sandbox),
                        dest_dir,
                        file_path,
                        false,
                    );
                    (*idx, file_path.clone(), meta)
                })
                .collect::<Vec<_>>()
        });
        #[cfg(not(unix))]
        let anchored: Option<
            Vec<(usize, PathBuf, std::io::Result<fast_io::EntryMetadata>)>,
        > = None;
        let stat_results: Vec<(usize, PathBuf, std::io::Result<fast_io::EntryMetadata>)> =
            match anchored {
                Some(results) => results,
                None => crate::parallel_io::map_blocking(
                    stat_paths,
                    self.parallel_thresholds
                        .for_op(crate::parallel_io::ParallelOp::Stat),
                    move |(idx, file_path)| {
                        let meta =
                            fs::symlink_metadata(&file_path).map(fast_io::EntryMetadata::from);
                        (idx, file_path, meta)
                    },
                ),
            };

        // Phase C: Sequential post-processing with stat results.
        // Pre-size for the expected minority that need transfer.
        let needs_metadata_apply = metadata_opts.requires_apply();
        let mut files_to_transfer = Vec::with_capacity(stat_results.len() / 4 + 1);
        let mut pending = stat_results;
        let mut stood_in = false;
        // Built on the first failed stat of a hard-linked file only.
        let last_members = std::cell::OnceCell::new();
        let has_later_member = |idx: usize, entry: &FileEntry| {
            self.config.flags.hard_links
                && entry.hlinked()
                && entry.hardlink_idx().is_some_and(|gnum| {
                    last_members
                        .get_or_init(|| self.last_hardlink_members(range.start))
                        .get(&gnum)
                        .is_some_and(|&last| last > idx)
                })
        };
        while !pending.is_empty() {
            let mut resweep = false;
            for (idx, file_path, stat_result) in std::mem::take(&mut pending) {
                let entry = &self.file_list[idx];
                let follower = is_hardlink_follower(entry);
                // An earlier member settled the group while this one waited.
                if follower && !self.hardlink_follower_stands_in(idx, entry) {
                    continue;
                }
                let decision = 'decide: {
                    // upstream: generator.c:2629-2703 - a stat that failed for any
                    // reason but ENOENT is reported and the file skipped, once
                    // the size bounds and try_dests_reg() have had their say;
                    // only a missing destination proceeds as new.
                    let mut stat_error = None;
                    let mut dest_meta = match stat_result {
                        Ok(meta) => Some(meta),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                        Err(error) => {
                            stat_error = Some(error);
                            None
                        }
                    };
                    // upstream: generator.c:1709-1713 - under --fake-super the
                    // generator's link_stat() goes through x_lstat(), which folds the
                    // %stat record in; a record that does not parse is fatal
                    // (xattrs.c:1300-1305).
                    if self.config.fake_super
                        && let Some(meta) = dest_meta.take()
                    {
                        dest_meta = Some(
                            metadata::fold_fake_super_stat(&file_path, meta).map_err(|error| {
                                let name = self.full_fname_in_dest(dest_dir, &file_path);
                                metadata::rename_corrupt_fake_super(error, name)
                            })?,
                        );
                    }
                    // upstream: generator.c:3359-3364 generate_files() - the per-file
                    // generate loop pokes maybe_send_keepalive once the I/O lull has
                    // elapsed so a remote sender's --timeout does not fire while the
                    // generator quick-checks a long run of up-to-date files without
                    // writing any NDX request. A strict no-op unless --timeout is set
                    // (allowed_lull None), keeping the default path wire-identical,
                    // and before the first write: the connection's first poke is the
                    // per-entry check where records are written (receiver::loopchk).
                    let _ = writer.maybe_send_keepalive_once_written();
                    // upstream: generator.c:2165 - only ENOENT counts as missing.
                    if stat_error.is_none()
                        && self.skip_regular_by_existence_gate(
                            writer,
                            entry,
                            dest_dir,
                            &file_path,
                            dest_meta.as_ref(),
                            metadata_opts,
                        )
                    {
                        break 'decide Decision::SkippedHardLink;
                    }
                    // upstream: generator.c:2562-2576 - the max/min-size skip is
                    // tested per file after the `--ignore-existing` "exists" notice
                    // (1798) and before the `--update` "is newer" notice (2138), so
                    // the size notices interleave with the other skip notices in
                    // strict flist order rather than as a separate batch. An absent
                    // file hits the same skip (generator.c:2082-2096, after the
                    // not-creating check at 1368).
                    if has_size_bounds
                        && self.emit_size_bound_skip(writer, entry, min_size, max_size)
                    {
                        break 'decide Decision::Skipped;
                    }
                    if let Some(ref meta) = dest_meta {
                        if update_only
                            && dest_type_matches_source(&file_path, entry)
                            && dest_mtime_newer(meta, entry, modify_window)
                        {
                            // upstream: generator.c:2579 - the `-u` skip is guarded by
                            // `stype == ftype`, so a newer destination only suppresses
                            // the transfer when it is the SAME file type as the source.
                            // A type mismatch (e.g. dest symlink vs source regular file)
                            // always transfers regardless of mtime.
                            //
                            // upstream: generator.c:2581-2582 - `if (INFO_GTE(SKIP, 1))
                            // rprintf(FINFO, "%s is newer\n", fname)`. Report the skip on
                            // the same sink as itemize so the ordering matches upstream.
                            if logging::info_gte(logging::InfoFlag::Skip, 1) {
                                let name = entry.path().to_string_lossy();
                                let _ = self.emit_info_line(writer, &format!("{name} is newer\n"));
                            }
                            break 'decide Decision::SkippedHardLink;
                        }
                        if quick_check_matches(
                            entry,
                            &file_path,
                            meta,
                            ignore_times,
                            size_only,
                            always_checksum,
                            modify_window,
                        ) {
                            // upstream: generator.c:2730 - itemize() with iflags=0 for an
                            // up-to-date file; the attr-comparison may still surface a
                            // metadata-only row (perms/owner/group differing while
                            // size+mtime match).
                            // The `x` column is now part of itemize_existing_flags
                            // itself (upstream generator.c:655-660).
                            let unchanged_iflags =
                                self.itemize_existing_flags(entry, &file_path, Some(meta), 0);
                            self.apply_no_change_metadata(
                                writer,
                                dest_dir,
                                idx,
                                &file_path,
                                entry,
                                meta,
                                metadata_opts,
                                metadata_errors,
                                acl_cache,
                                acl_id_map,
                                emit_itemize,
                                unchanged_iflags,
                                has_acls,
                                needs_metadata_apply,
                            );
                            // upstream: generator.c:2735-2739
                            self.send_generator_success(writer, idx, Settled::InPlace)?;
                            break 'decide Decision::UpToDate;
                        }
                        // upstream: generator.c:2743 - after a failed quick check,
                        // `--append` leaves a regular destination that is already at
                        // least as long as the source untouched: no data request and
                        // no attribute update.
                        if append && meta.is_file() && append_skips(meta.len(), entry.size()) {
                            break 'decide Decision::SkippedHardLink;
                        }
                    } else if has_reference_dirs {
                        let full_fname = |path: &Path| self.full_fname_in_dest(dest_dir, path);
                        #[cfg(unix)]
                        let xattr_filter = self.xattr_name_filter().map(|set| {
                            move |name: &str| {
                                set.xattr_name_allowed(name, filters::XattrSide::Receiver)
                            }
                        });
                        let target = AltDestTarget {
                            dest_dir,
                            #[cfg(unix)]
                            sandbox,
                            temp_dir: self.config.temp_dir.as_deref(),
                            inplace: self.config.write.inplace,
                            fsync: self.config.write.fsync,
                            #[cfg(unix)]
                            xattrs: self.config.flags.xattrs.then(|| XattrCopy {
                                filter: xattr_filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool),
                                am_root: self.config.am_root(),
                            }),
                            full_fname: &full_fname,
                        };
                        let mut xfer_errors = Vec::new();
                        let outcome = try_reference_dest(
                            entry,
                            &target,
                            &self.config.reference_directories,
                            ignore_times,
                            size_only,
                            always_checksum,
                            modify_window,
                            metadata_opts,
                            metadata_errors,
                            acl_cache,
                            acl_id_map,
                            BasisTrust::for_connection(&self.config.connection),
                            &mut xfer_errors,
                        );
                        // upstream: generator.c:1016-1058 - copy_altdest_file()'s
                        // FERROR_XFER lines come from the generator.
                        for (what, error) in &xfer_errors {
                            let _ = self.emit_generator_error_xfer(writer, what, error);
                        }
                        match outcome {
                            // upstream: generator.c:2631-2636 - try_dests_reg() == -2
                            ReferenceOutcome::Created => {
                                self.send_generator_success(writer, idx, Settled::InPlace)?;
                                break 'decide Decision::UpToDate;
                            }
                            ReferenceOutcome::LeftInReference => {
                                self.send_generator_success(writer, idx, Settled::InPlace)?;
                                break 'decide Decision::LeftInReference;
                            }
                            // upstream: generator.c:2637-2641 - j >= 0 transfers
                            // against the alt basis with statret = 0.
                            ReferenceOutcome::Basis => stat_error = None,
                            ReferenceOutcome::Unmatched => {}
                        }
                    }
                    // upstream: generator.c:2689-2700 - a member that is not the
                    // last of its hard-link group waits for a later one before
                    // the errno is looked at.
                    if let Some(error) = stat_error {
                        if has_later_member(idx, entry) {
                            self.note_hardlink_waits(idx, entry);
                        } else {
                            self.report_waiting_members(
                                writer,
                                dest_dir,
                                #[cfg(unix)]
                                sandbox,
                                entry,
                            );
                            self.report_dest_stat_failure(writer, dest_dir, &file_path, &error);
                        }
                        break 'decide Decision::StatFailed;
                    }
                    // upstream: generator.c:2595-2623 -
                    //   `if (statret == 0 && !(stype == FT_REG || (write_devices && stype == FT_DEVICE))) {
                    //        if (delete_item(fname, sx.st.st_mode, del_opts | DEL_FOR_FILE) != 0)
                    //                goto cleanup;
                    //        statret = -1; stat_errno = ENOENT; }`
                    //
                    // A destination that is not a regular file is REMOVED here, before
                    // the delta is requested. Leaving it standing is not equivalent:
                    // the commit's rename replaces a FIFO or a symlink by accident and
                    // fails outright on a directory, `--backup` never sees the
                    // displaced node, and an inplace or appending write goes THROUGH
                    // the obstacle instead of over it.
                    //
                    // This is `delete_item`'s `DEL_FOR_FILE` arm, so it routes to the
                    // same `make_way_for_replacement` the symlink, FIFO, socket, and
                    // device creators use - one removal, one set of diagnostics. A
                    // refusal is reported inside; skipping the entry here is upstream's
                    // `goto cleanup`.
                    #[cfg(any(unix, windows))]
                    if dest_meta.as_ref().is_some_and(|meta| {
                        dest_blocks_regular_file(meta, self.config.write.write_devices)
                    }) {
                        if self
                            .make_way_for_replacement(
                                writer,
                                &file_path,
                                entry.path(),
                                dest_dir,
                                #[cfg(unix)]
                                sandbox,
                                MakeWayFor::File,
                            )
                            .is_err()
                        {
                            break 'decide Decision::Skipped;
                        }
                        // upstream: generator.c:2612-2613 - `statret = -1; stat_errno =
                        // ENOENT;`. The obstacle is gone, so every decision below sees
                        // an absent destination: ITEM_IS_NEW on the itemize row and a
                        // created-file tally rather than a replacement.
                        dest_meta = None;
                    }

                    // upstream: generator.c:599-667 itemize() - compute the base itemize
                    // flags before the data transfer so the row reflects attribute
                    // changes against the pre-transfer destination. A non-existent dest
                    // (statret < 0) is ITEM_IS_NEW; an existing one OR-s the per-attr
                    // report bits onto ITEM_TRANSFER.
                    let base_iflags = self.itemize_existing_flags(
                        entry,
                        &file_path,
                        dest_meta.as_ref(),
                        transfer_seed,
                    );
                    if base_iflags & crate::generator::ItemFlags::ITEM_IS_NEW != 0 {
                        // upstream: receiver.c:1043-1044 - a regular file being received
                        // whose destination was absent (ITEM_IS_NEW) bumps
                        // stats.created_files; reg is the implicit remainder of the
                        // "Number of created files" breakdown. Counts a new empty file
                        // too, since it is still requested and materialised.
                        self.record_created(entry.mode());
                    }
                    // upstream: generator.c:2872-2884 - the generator emits the transfer
                    // itemize right after write_ndx(ndx), in flist order. With
                    // log_before_transfer (`!am_server`, i.e. client mode) the row is
                    // written to stdout before the data moves, so emit it here in the
                    // linear candidate pass to preserve the interleaving with the
                    // skip/unchanged rows. Server-mode receivers defer to the pipeline
                    // (after the transfer completes) to match `log_before_transfer == 0`.
                    if emit_itemize && self.config.connection.client_mode {
                        let iflags = crate::generator::ItemFlags::from_raw(base_iflags);
                        // Deferred on the run_pipelined path so this transfer row
                        // interleaves with directory rows in flist-index order at flush
                        // time; emitted immediately on every other path.
                        let _ = self.emit_or_record_itemize(writer, idx, &iflags, entry);
                    }
                    files_to_transfer.push((idx, file_path, base_iflags));
                    Decision::Transfer
                };
                match decision {
                    // upstream: generator.c:3019-3052 handle_skipped_hlink() -
                    // the next member of the group is decided in this one's place.
                    Decision::SkippedHardLink => {
                        self.note_hardlink_skipped(idx, entry);
                        resweep |= entry.hlinked();
                        // upstream: generator.c:3019-3052 - once the last member
                        // is skipped, the ones that wait are decided again.
                        if self.hardlink_waits(entry) && !has_later_member(idx, entry) {
                            self.report_waiting_members(
                                writer,
                                dest_dir,
                                #[cfg(unix)]
                                sandbox,
                                entry,
                            );
                        }
                    }
                    // upstream: generator.c:2631-2637 - the name stays absent
                    // without FLAG_SKIP_HLINK, so a later member is decided as
                    // usual and this one is linked to it.
                    Decision::LeftInReference | Decision::StatFailed => {
                        self.note_hardlink_deferred(idx, entry);
                        resweep |= entry.hlinked();
                    }
                    Decision::UpToDate => {
                        self.note_hardlink_verified(idx);
                        if follower {
                            self.note_hardlink_follower_decided(idx, entry, true);
                        }
                    }
                    Decision::Transfer | Decision::Skipped if follower => {
                        let leads = matches!(decision, Decision::Transfer);
                        self.note_hardlink_follower_decided(idx, entry, leads);
                    }
                    Decision::Transfer | Decision::Skipped => {}
                }
            }
            if resweep {
                pending = self.stat_standing_in_followers(
                    range.clone(),
                    writer,
                    dest_dir,
                    #[cfg(unix)]
                    sandbox,
                    failed_dirs,
                    daemon_filters.as_mut(),
                    stats,
                    verbose_client,
                )?;
                stood_in |= !pending.is_empty();
            }
        }
        // Requests go out in file-list order.
        if stood_in {
            files_to_transfer.sort_unstable_by_key(|candidate| candidate.0);
        }
        Ok(files_to_transfer)
    }

    /// Applies the checks that drop a regular file before its destination is
    /// looked at: a directory above it that was skipped or failed, and the
    /// daemon's filter.
    ///
    /// # Errors
    ///
    /// As [`Self::daemon_refuses_non_dir`].
    #[allow(clippy::too_many_arguments)]
    fn admits_candidate<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        idx: usize,
        entry: &FileEntry,
        failed_dirs: Option<&FailedDirectories>,
        daemon_filters: Option<&mut crate::receiver::daemon_filter::DaemonFilterGate>,
        writer: &mut W,
        stats: &mut TransferStats,
        verbose_client: bool,
    ) -> io::Result<bool> {
        // upstream: generator.c:2026-2036 - a file below a directory
        // --existing skipped returns early and silently, before the daemon
        // filter check; it is neither refused nor counted. A hard-linked one
        // is skipped as such.
        if failed_dirs.is_some_and(|fd| fd.is_missing_or_below(entry.path())) {
            self.note_hardlink_skipped(idx, entry);
            return Ok(false);
        }
        // upstream: generator.c:2040-2054 - check_filter(&daemon_filter_list, ...)
        // rejects daemon-excluded files before accepting transfer data.
        // The refusal is never silent: generator.c:2048-2050 reports
        // `ERROR: daemon refused to receive file "%s"` as FERROR_XFER,
        // which a server receiver forwards to the pushing client rather
        // than writing to the daemon's own stderr. Dropping the file
        // without that frame would let a push of module-excluded files
        // exit 0 with no diagnostic at all. A refused hard-linked file is
        // skipped as such first (generator.c:2044-2047).
        if self.daemon_refuses_non_dir(daemon_filters, writer, entry)? {
            self.note_hardlink_skipped(idx, entry);
            stats.files_skipped += 1;
            return Ok(false);
        }
        if let Some(failed_parent) = failed_dirs.and_then(|fd| fd.failed_ancestor(entry.path())) {
            if verbose_client {
                info_log!(
                    Skip,
                    1,
                    "skipping {} (parent {} failed)",
                    entry.path().display(),
                    failed_parent.display()
                );
            }
            stats.files_skipped += 1;
            if is_hardlink_follower(entry) {
                self.note_hardlink_follower_decided(idx, entry, false);
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// Stats the followers in `range` that now stand in for the skipped
    /// earlier members of their groups, for the candidate pass to decide.
    ///
    /// upstream: generator.c:3019-3052 handle_skipped_hlink() - the generator
    /// reaches the next member as it walks on; this pass has walked past it.
    #[allow(clippy::too_many_arguments)]
    fn stat_standing_in_followers<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        range: std::ops::Range<usize>,
        writer: &mut W,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        failed_dirs: Option<&FailedDirectories>,
        mut daemon_filters: Option<&mut crate::receiver::daemon_filter::DaemonFilterGate>,
        stats: &mut TransferStats,
        verbose_client: bool,
    ) -> io::Result<Vec<(usize, PathBuf, std::io::Result<fast_io::EntryMetadata>)>> {
        let mut standing_in = Vec::new();
        for idx in range {
            let entry = &self.file_list[idx];
            if !entry.is_file()
                || !is_hardlink_follower(entry)
                || !self.hardlink_follower_stands_in(idx, entry)
                || !self.admits_candidate(
                    idx,
                    entry,
                    failed_dirs,
                    daemon_filters.as_deref_mut(),
                    writer,
                    stats,
                    verbose_client,
                )?
            {
                continue;
            }
            let file_path = dest_dir.join(entry.path());
            #[cfg(unix)]
            let meta = match sandbox {
                Some(sandbox) => {
                    super::super::directory::dest_lstat(Some(sandbox), dest_dir, &file_path, false)
                }
                None => fs::symlink_metadata(&file_path).map(fast_io::EntryMetadata::from),
            };
            #[cfg(not(unix))]
            let meta = fs::metadata(&file_path).map(fast_io::EntryMetadata::from);
            standing_in.push((idx, file_path, meta));
        }
        Ok(standing_in)
    }

    /// Reports a `--dry-run` receive and returns the items whose NDX + iflags
    /// still have to cross the wire, in flist-index order.
    ///
    /// This is the single dry-run reporting pass shared by both receiver
    /// drivers (`run_pipelined` and `run_pipelined_incremental`). Upstream runs
    /// the identical `recv_generator()` per-entry loop under `--dry-run`; only
    /// the data transfer and the filesystem mutation are suppressed
    /// (`set_file_attrs()` returns early when `dry_run`, rsync.c:532-533;
    /// `do_mkdir`/`do_unlink` are `if (dry_run) return 0;`, syscall.c:1242, 2590).
    /// The `itemize()` call and the receiver's `created_files` tally always run,
    /// so `-ni` prints a row for every changing entry (`>f+++++++++`,
    /// `cd+++++++++`, `cL+++++++++`, ...) and `--stats` reports the counts a real
    /// run would produce. oc's remote receive paths early-return out of the
    /// directory-creation, symlink, and candidate passes when
    /// `skip_dest_writes()` is set, so this read-only pass is the only place the
    /// rows and tallies are produced. Nothing is written to the destination.
    ///
    /// Recording (not immediate emission) keeps the rows interleaved in
    /// flist-index order via the deferred flush (`flush_itemize_rows`), matching
    /// upstream's single flist-index-order walk. `record_itemize` gates on
    /// `should_emit_itemize() && client_mode`, so it is a no-op for a plain `-n`
    /// (no `-i`) and for a server-mode receiver (a push dry run, whose rows
    /// travel as wire iflags and are printed by the client's sender); the
    /// created-file tally is deliberately outside that gate because upstream
    /// counts it in the receiver regardless of `-i` (receiver.c:1106-1120).
    ///
    /// `candidates` is the regular-file candidate list from
    /// [`Self::build_files_to_transfer`]; a regular file it dropped (daemon
    /// filter, `--max-size`/`--min-size`) is neither reported nor requested,
    /// mirroring upstream's `goto cleanup` before `notify_others`. Hard-link
    /// followers are reported but never requested - the candidate pass excludes
    /// them because upstream services them through `finish_hard_link()`.
    ///
    /// The plan covers the flat-index range `range` - the whole list on the
    /// batch drivers, one sub-list on the INC_RECURSE streaming walk.
    /// `candidates` must come from the same range; every returned index stays a
    /// global flat index.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2305-2308` - directory `itemize()` (runs under dry-run).
    /// - `generator.c:2869-2881` - regular-file `itemize()` at `notify_others`,
    ///   reached even when `!do_xfers`.
    /// - `generator.c:2451` / `generator.c:2538` - symlink / special `itemize()`.
    /// - `generator.c:670-689` - `itemize()` writes NDX + iflags for every entry
    ///   whose flags are significant, transfer or not.
    /// - `receiver.c:1030-1044` / `sender.c:647-661` - `ITEM_IS_NEW` bumps
    ///   `stats.created_files` plus the per-type counter.
    pub(in crate::receiver) fn plan_dry_run_in_range<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        range: std::ops::Range<usize>,
        dest_dir: &Path,
        candidates: &[(usize, PathBuf, u32)],
    ) -> Vec<DryRunItem> {
        // upstream: generator.c:731 - the quick-check mtime gate keys on
        // ignore_times alone; -t/--times only governs whether mtime is applied.
        let ignore_times = self.config.flags.ignore_times;
        let size_only = self.config.file_selection.size_only;
        let modify_window = self.config.file_selection.modify_window;
        let always_checksum = if self.config.flags.checksum {
            Some(self.get_checksum_algorithm())
        } else {
            None
        };
        let requestable: HashSet<usize> = candidates.iter().map(|&(idx, ..)| idx).collect();
        let mut plan = Vec::with_capacity(candidates.len());
        for (idx, entry) in self.file_list[range.clone()]
            .iter()
            .enumerate()
            .map(|(i, e)| (range.start + i, e))
        {
            // upstream: generator.c:3343 - `if (!F_IS_ACTIVE(file)) continue;`
            if !entry.is_active() {
                continue;
            }
            // upstream: generator.c:2157-2163 - a `--delete-missing-args`
            // entry returns before any itemize(), so it is never requested.
            if self.config.file_selection.delete_missing_args && entry.mode() == 0 {
                continue;
            }
            let is_candidate = !entry.is_file() || requestable.contains(&idx);
            if !is_candidate && !is_hardlink_follower(entry) {
                continue;
            }
            let rel = entry.path();
            let dest_path = if rel.as_os_str() == "." {
                dest_dir.to_path_buf()
            } else {
                dest_dir.join(rel)
            };
            // upstream: generator.c:2165-2220 - the existence gate precedes the
            // `do_xfers` split for every file type; regular files were gated
            // in the candidate pass.
            if !entry.is_file()
                && self
                    .skip_non_regular_by_existence_gate(&mut *writer, entry, dest_dir, &dest_path)
                    .is_some()
            {
                continue;
            }
            let raw = self.dry_run_entry_iflags(
                entry,
                &dest_path,
                ignore_times,
                size_only,
                always_checksum,
                modify_window,
            );
            let iflags = crate::generator::ItemFlags::from_raw(raw);
            self.record_itemize(idx, &iflags, entry, None);
            if raw & crate::generator::ItemFlags::ITEM_IS_NEW != 0 {
                self.record_created(entry.mode());
            }
            if is_candidate && iflags.has_significant_flags() {
                plan.push((idx, raw));
            }
        }
        plan
    }

    /// Drops the up-to-date files from `candidates`, leaving the ones a real
    /// run would transfer.
    ///
    /// Under `--dry-run` the candidate pass admits every file and leaves the
    /// quick check to the plan. A `--read-batch` replay has no plan - the
    /// recorded rows are the report - but still needs to know which updates
    /// this destination asks for.
    ///
    /// upstream: generator.c:2724-2740 - `quick_check_ok()` runs before the
    /// `do_xfers` split, so a dry run writes the same requests to
    /// `batch_gen_fd` as a real one.
    pub(in crate::receiver) fn retain_dry_run_transfers(
        &self,
        candidates: &mut Vec<(usize, PathBuf, u32)>,
        metadata_opts: &MetadataOptions,
    ) {
        let ignore_times = self.config.flags.ignore_times;
        let size_only = self.config.file_selection.size_only;
        let modify_window = self.config.file_selection.modify_window;
        let trust = BasisTrust::for_connection(&self.config.connection);
        let always_checksum = self
            .config
            .flags
            .checksum
            .then(|| self.get_checksum_algorithm());
        candidates.retain(|(idx, dest_path, _)| {
            use crate::generator::ItemFlags;
            let entry = &self.file_list[*idx];
            let iflags = self.dry_run_entry_iflags(
                entry,
                dest_path,
                ignore_times,
                size_only,
                always_checksum,
                modify_window,
            );
            if iflags & ItemFlags::ITEM_TRANSFER == 0 {
                return false;
            }
            // upstream: generator.c:2629-2636 - try_dests_reg() settles an
            // absent file from a reference directory without a transfer.
            iflags & ItemFlags::ITEM_IS_NEW == 0
                || !reference_stands_in(
                    entry,
                    &self.config.reference_directories,
                    ignore_times,
                    size_only,
                    always_checksum,
                    modify_window,
                    metadata_opts,
                    trust,
                )
        });
    }

    /// Counts the directories a `--dry-run` plan would create, for the
    /// summary's `directories_created` field.
    ///
    /// upstream: `receiver.c:999-1004` - `stats.created_dirs++` under
    /// `iflags & ITEM_IS_NEW`, which runs whether or not the mkdir happened.
    pub(in crate::receiver) fn new_dir_count(&self, plan: &[DryRunItem]) -> u64 {
        plan.iter()
            .filter(|&&(idx, iflags)| {
                self.file_list[idx].is_dir()
                    && iflags & crate::generator::ItemFlags::ITEM_IS_NEW != 0
            })
            .count() as u64
    }

    /// Computes the itemize flags a single entry would carry on a `--dry-run`
    /// receive, by comparing the sender's file-list entry against the current
    /// (pre-transfer) destination via a read-only `lstat`.
    ///
    /// The classification mirrors the non-dry-run record sites so a dry run
    /// predicts exactly what the real transfer would print: a new entry
    /// (destination absent) is `ITEM_IS_NEW`; an existing one OR-s the per-attr
    /// report bits computed by [`Self::itemize_existing_flags`] /
    /// [`Self::existing_dir_iflags`]. `render_itemize_line`'s significance gate
    /// then drops an all-unchanged existing entry, matching upstream.
    fn dry_run_entry_iflags(
        &self,
        entry: &FileEntry,
        dest_path: &Path,
        ignore_times: bool,
        size_only: bool,
        always_checksum: Option<protocol::ChecksumAlgorithm>,
        modify_window: metadata::ModifyWindow,
    ) -> u32 {
        use crate::generator::ItemFlags;
        // upstream: generator.c:662-667 - the negative-statret leg of itemize()
        let new_iflags = |base: u32| self.itemize_existing_flags(entry, dest_path, None, base);
        if entry.is_dir() {
            // upstream: generator.c:2306-2308 - new dir -> ITEM_LOCAL_CHANGE |
            // ITEM_IS_NEW; existing dir -> itemize() attribute diff.
            // upstream: generator.c:2153, 2275-2279 - the stat follows a
            // symlink only under keep_dirlinks, and a non-directory in the way
            // leaves `statret = -1`, so the directory that replaces it is new.
            let found = fs::symlink_metadata(dest_path).is_ok_and(|meta| {
                meta.is_dir()
                    || (meta.is_symlink()
                        && self.config.flags.keep_dirlinks
                        && fs::metadata(dest_path).is_ok_and(|target| target.is_dir()))
            });
            if found {
                self.existing_dir_iflags(entry, dest_path)
            } else {
                new_iflags(ItemFlags::ITEM_LOCAL_CHANGE)
            }
        } else if entry.is_symlink() {
            // upstream: generator.c:2404-2453 - an up-to-date symlink (same
            // target) is metadata-only. A recreated one is itemized with base
            // ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE (generator.c:2451-2452):
            // when the existing destination is itself a symlink, `statret`
            // stays 0 and itemize() diffs the attributes against that lstat; a
            // non-symlink obstacle flips `statret` to -1 (generator.c:2449-2450)
            // and an absent destination arrives with it, so both are
            // ITEM_IS_NEW. Mirror the receiver's create_symlinks classification.
            let base = ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_REPORT_CHANGE;
            match fs::symlink_metadata(dest_path).map(fast_io::EntryMetadata::from) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    match fast_io::read_link_target(dest_path) {
                        Ok(target) if entry.link_target() == Some(&target) => 0,
                        _ => self.itemize_existing_flags(entry, dest_path, Some(&meta), base),
                    }
                }
                Ok(_) | Err(_) => self.itemize_existing_flags(entry, dest_path, None, base),
            }
        } else if entry.is_device() || entry.is_special() {
            // upstream: generator.c:2535-2539 - a node newly materialised via do_mknod
            // is itemized from ITEM_LOCAL_CHANGE | ITEM_REPORT_CHANGE and is
            // ITEM_IS_NEW; an existing node of the same type is metadata-only.
            match fs::symlink_metadata(dest_path) {
                Ok(_) => 0,
                Err(_) => new_iflags(ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_REPORT_CHANGE),
            }
        } else {
            // upstream: generator.c:2869-2881 - regular file at notify_others:
            // absent -> ITEM_TRANSFER | ITEM_IS_NEW; present and quick-check
            // match -> itemize(...,0,...); present and differing -> ITEM_TRANSFER
            // plus the attribute diff.
            // upstream: generator.c:2595-2612 - an entry a regular file cannot
            // be written over is deleted first (do_unlink() and do_rmdir() are
            // no-ops in a dry run) and leaves `statret = -1`, so the row is new.
            match fs::symlink_metadata(dest_path).map(fast_io::EntryMetadata::from) {
                Ok(meta) if !dest_blocks_regular_file(&meta, self.config.write.write_devices) => {
                    let base = if quick_check_matches(
                        entry,
                        dest_path,
                        &meta,
                        ignore_times,
                        size_only,
                        always_checksum,
                        modify_window,
                    ) {
                        0
                    } else {
                        transfer_seed(always_checksum.is_some())
                    };
                    self.itemize_existing_flags(entry, dest_path, Some(&meta), base)
                }
                Ok(_) | Err(_) => new_iflags(transfer_seed(always_checksum.is_some())),
            }
        }
    }

    /// Computes the itemize flags for `entry`, mirroring upstream `itemize()`
    /// (`generator.c:595-668`).
    ///
    /// `dest_meta` models upstream's `statret`: `Some(meta)` is the
    /// `statret >= 0` leg (`generator.c:599`) where the pre-transfer
    /// destination stat is compared attribute by attribute, and `None` is the
    /// negative-statret leg (`generator.c:662-667`) where the destination is
    /// absent and the row is simply `ITEM_IS_NEW`.
    ///
    /// `base` is `ITEM_TRANSFER` for a file being transferred, or `0` for an
    /// up-to-date file (quick-check match). The returned raw flags OR `base`
    /// with `ITEM_REPORT_{SIZE,TIME,PERMS,OWNER,GROUP}` for every attribute that
    /// differs between `entry` (the sender's view) and `dest_meta` (the
    /// pre-transfer destination stat). Both regular files (quick-check match)
    /// and existing directories reach this path: the `ITEM_REPORT_SIZE` check
    /// is gated on `entry.is_file()` so it never fires for a directory, and
    /// `keep_time` follows upstream's per-type gating on `--omit-dir-times` /
    /// `--omit-link-times` (`generator.c:603-612`).
    /// The iflags of a phase-2 redo request for `idx`, or `None` when the
    /// destination cannot be stat'd and the file is skipped.
    ///
    /// upstream: generator.c:3157-3197 re-enters recv_generator() for the
    /// redo index, which re-stats the destination (generator.c:2689-2703
    /// reports and skips any failure but ENOENT) and itemizes the request
    /// against it (generator.c:2874-2880). The failed temp was discarded, so a
    /// new file is still absent and goes out as `ITEM_IS_NEW`
    /// (generator.c:667); an existing one carries its attribute report bits.
    pub(in crate::receiver) fn redo_request_iflags<
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        writer: &mut W,
        idx: usize,
        file_path: &Path,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    ) -> io::Result<Option<u32>> {
        #[cfg(unix)]
        let stat = super::super::directory::dest_lstat(sandbox, dest_dir, file_path, true);
        #[cfg(not(unix))]
        let stat = fs::metadata(file_path).map(fast_io::EntryMetadata::from);
        let dest_meta = match stat {
            Ok(meta) if self.config.fake_super => {
                Some(metadata::fold_fake_super_stat(file_path, meta)?)
            }
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                let what = format!(
                    "recv_generator: failed to stat {}",
                    self.full_fname_in_dest(dest_dir, file_path)
                );
                let _ = self.emit_generator_error_xfer(writer, &what, &error);
                return Ok(None);
            }
        };
        Ok(Some(self.itemize_existing_flags(
            &self.file_list[idx],
            file_path,
            dest_meta.as_ref(),
            transfer_seed(self.config.flags.checksum),
        )))
    }

    pub(in crate::receiver) fn itemize_existing_flags(
        &self,
        entry: &FileEntry,
        path: &Path,
        dest_meta: Option<&fast_io::EntryMetadata>,
        base: u32,
    ) -> u32 {
        use crate::generator::ItemFlags;
        let mut iflags = base;
        let Some(dest_meta) = dest_meta else {
            // upstream: generator.c:661-665 - the negative-statret leg is not
            // ITEM_IS_NEW alone: it first runs `xattr_diff(file, NULL, 1)`,
            // which compares the sender's list against an empty destination
            // (xattrs.c:586-592 sets `rec_cnt = 0` for a NULL `sxp`), so a
            // brand-new file carrying xattrs reports the `x` column too.
            if self.xattr_itemize_active() && self.dest_xattrs_differ(entry, None) {
                iflags |= ItemFlags::ITEM_REPORT_XATTR;
            }
            return iflags | ItemFlags::ITEM_IS_NEW;
        };
        // upstream: generator.c:605 - S_ISREG(file->mode) && F_LENGTH(file) != st_size
        if entry.is_file() && entry.size() != dest_meta.len() {
            iflags |= ItemFlags::ITEM_REPORT_SIZE;
        }
        // upstream: generator.c:615-619 - REPORT_TIME is a TWO-branch ternary,
        // not a single `keep_time &&` test:
        //
        //     } else if (keep_time
        //      ? mtime_differs(&sxp->st, file)
        //      : iflags & (ITEM_TRANSFER|ITEM_LOCAL_CHANGE) && !(iflags & ITEM_MATCHED)
        //       && (!(iflags & ITEM_XNAME_FOLLOWS) || *xname))
        //             iflags |= ITEM_REPORT_TIME;
        //
        // With `keep_time` the row reports a genuine mtime difference. Without
        // it (no `--times`) every transfer/local-change row reports the time as
        // changed, because the receiver is about to leave the destination mtime
        // at "now" instead of the sender's value - which is what makes a plain
        // `rsync -i src/ dst/` print `>f..T......` rather than `>f.........`.
        // upstream: generator.c:597-601 - `keep_time` is not `preserve_mtimes`;
        // it is type-gated:
        //
        //     int keep_time = !preserve_mtimes ? 0
        //         : S_ISDIR(file->mode) ? !omit_dir_times
        //         : S_ISLNK(file->mode) ? !omit_link_times
        //         : 1;
        //
        // Under `-O`/`-J` the receiver deliberately leaves that type's mtime
        // alone, so upstream drops to the `!keep_time` branch for it rather
        // than comparing a timestamp it is not going to set. Both flags do
        // reach the receiver's flag set (core sets them on the embedded-SSH and
        // daemon pull paths); an older comment here claimed otherwise.
        let keep_time = self.config.flags.times
            && !(entry.is_dir() && self.config.effective_omit_dir_times())
            && !(entry.is_symlink() && self.config.flags.omit_link_times);
        let report_time = if keep_time {
            // upstream: generator.c:465-472 - `mtime_differs()` is
            // `!same_time(...)`, which applies the `--modify-window` tolerance
            // and, for a negative window, compares nanoseconds too
            // (util1.c:1867-1877). A raw `!=` on whole seconds ignored both.
            let (dest_secs, dest_nsec) = dest_mtime(dest_meta);
            !self.config.file_selection.modify_window.same_time(
                dest_secs,
                dest_nsec,
                entry.mtime(),
                entry.mtime_nsec(),
            )
        } else {
            // upstream: generator.c:617-619 - all three conjuncts.
            //
            // ITEM_MATCHED (rsync.h:268, log-only bit 18) is set by upstream's
            // `unchanged_attrs()`/hard-link bookkeeping; nothing in oc sets it
            // yet, so this conjunct cannot fire today. It is written out
            // anyway so the predicate stays a faithful transcription and
            // starts working the moment the bit is produced.
            //
            // The third conjunct is `!(iflags & ITEM_XNAME_FOLLOWS) || *xname`.
            // `xname` (the fuzzy-basis / hard-link-leader name) is not part of
            // this function's inputs and no call site seeds
            // ITEM_XNAME_FOLLOWS, so the `|| *xname` alternative is
            // unreachable; the conservative `== 0` half is transcribed here.
            iflags & (ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_LOCAL_CHANGE) != 0
                && iflags & ItemFlags::ITEM_MATCHED == 0
                && iflags & ItemFlags::ITEM_XNAME_FOLLOWS == 0
        };
        if report_time {
            iflags |= ItemFlags::ITEM_REPORT_TIME;
        }
        // upstream: generator.c:618-623 - under `--crtimes` the generator reads
        // the destination's creation time and reports a difference through
        // `same_time()`:
        //
        //     if (crtimes_ndx) {
        //         if (sxp->crtime == 0)
        //             sxp->crtime = get_create_time(fnamecmp, &sxp->st);
        //         if (!same_time(sxp->crtime, 0, F_CRTIME(file), 0))
        //             iflags |= ITEM_REPORT_CRTIME;
        //     }
        //
        // `get_create_time()` yields 0 when the birth time cannot be read
        // (utils.c), which `created()` returning `Err` reproduces: 0 differs
        // from any real sender crtime, so the column reports a change - the
        // same direction upstream takes. Upstream places this test between the
        // atime and perms comparisons; the order of independently OR-ed bits is
        // immaterial, and keeping it out of the `cfg(unix)` block below lets
        // Windows (which does carry a creation time) report the column too.
        if self.config.flags.crtimes {
            let dest_crtime = dest_meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64);
            // upstream: util1.c:1867 - `same_time()` honours `--modify-window`,
            // and both crtime arguments carry a zero nsec component.
            if !self.config.file_selection.modify_window.same_time(
                dest_crtime,
                0,
                entry.crtime(),
                0,
            ) {
                iflags |= ItemFlags::ITEM_REPORT_CRTIME;
            }
        }
        #[cfg(unix)]
        {
            // upstream: generator.c:620-622 - `atimes_ndx && !S_ISDIR &&
            // !S_ISLNK && !same_time(F_ATIME(file), 0, sxp->st.st_atime, 0)`.
            // Both nsec arguments are literal zeros upstream, but the
            // comparison still goes through `same_time()`, so a positive
            // `--modify-window` tolerates drift here exactly as it does for the
            // mtime. A raw `!=` ignored the window.
            if self.config.flags.atimes
                && !entry.is_dir()
                && !entry.is_symlink()
                && !self.config.file_selection.modify_window.same_time(
                    entry.atime(),
                    0,
                    dest_meta.atime(),
                    0,
                )
            {
                iflags |= ItemFlags::ITEM_REPORT_ATIME;
            }
            // Symlinks join the perm compare only where oc can actually chmod
            // a link (`metadata::CAN_CHMOD_SYMLINK` = macOS/BSD), so a reported
            // `p` is always backed by an applied chmod. Upstream defines
            // `CAN_CHMOD_SYMLINK` whenever HAVE_LCHMOD or HAVE_SETATTRLIST
            // (rsync.h:501-503, probed at configure.ac:911,918); where it is
            // undefined the `#ifndef` at generator.c:631-633 skips the compare.
            // On Linux the const is false and a link's `st_mode` is a fixed
            // 0777, so nothing is reported or applied. The matching apply lives
            // in metadata::apply_symlink_permissions_from_entry, and the same
            // guard gates engine's local-copy change-set detection.
            //
            // The compare itself is an if/else-if (generator.c:635-641), not a
            // lone `preserve_perms` test:
            //
            //     if (preserve_perms) {
            //         if (!BITS_EQUAL(sxp->st.st_mode, file->mode, CHMOD_BITS))
            //             iflags |= ITEM_REPORT_PERMS;
            //     } else if (preserve_executability
            //      && ((sxp->st.st_mode & 0111 ? 1 : 0) ^ (file->mode & 0111 ? 1 : 0)))
            //         iflags |= ITEM_REPORT_PERMS;
            //
            // Under `-E` without `-p` the receiver copies only the
            // executability bit, so only a change in *whether* the file is
            // executable is a permission change - the other mode bits stay as
            // they are and must not raise the `p` column.
            if !entry.is_symlink() || metadata::CAN_CHMOD_SYMLINK {
                if self.config.flags.perms {
                    const CHMOD_BITS: u32 = 0o7777;
                    if (dest_meta.mode() & CHMOD_BITS) != (entry.mode() & CHMOD_BITS) {
                        iflags |= ItemFlags::ITEM_REPORT_PERMS;
                    }
                } else if self.config.flags.preserve_executability
                    && (dest_meta.mode() & 0o111 != 0) != (entry.mode() & 0o111 != 0)
                {
                    iflags |= ItemFlags::ITEM_REPORT_PERMS;
                }
            }
            // upstream: generator.c:642-643 - uid_ndx && am_root && uid differs,
            // where am_root honours --super / --no-super (options.c:703-704).
            let am_root = self.config.super_mode.unwrap_or_else(metadata::am_root);
            if self.config.flags.owner
                && am_root
                && let Some(uid) = entry.uid()
                && dest_meta.uid() != uid
            {
                iflags |= ItemFlags::ITEM_REPORT_OWNER;
            }
            // upstream: generator.c:644-645 - `gid_ndx && !(file->flags &
            // FLAG_SKIP_GROUP) && sxp->st.st_gid != (gid_t)F_GROUP(file)`.
            //
            // FLAG_SKIP_GROUP is stamped on the mapped id at uidlist.c:317
            // (`!am_root && !is_in_group(id2)`), so a non-root receiver that
            // does not belong to the sender's group neither chowns
            // (rsync.c:668) nor reports the group as changed. Without this
            // test an unprivileged pull printed `g` on every file whose group
            // it could never set.
            if self.config.flags.group
                && let Some(gid) = entry.gid()
                && dest_meta.gid() != gid
                && metadata::group_is_settable(gid, am_root)
            {
                iflags |= ItemFlags::ITEM_REPORT_GROUP;
            }
        }
        // upstream: generator.c:646-652 - with `preserve_acls` and a non-symlink
        // the generator reads the destination ACL (`get_acl`) and probes whether
        // applying the sender's cached ACL would change it
        // (`set_acl(NULL, file, sxp, file->mode)`); a non-zero return lights the
        // `a` column. Symlinks are excluded exactly as upstream's
        // `!S_ISLNK(file->mode)` guard, since their own ACL is never applied.
        if self.acl_itemize_active() && !entry.is_symlink() && self.dest_acl_differs(entry, path) {
            iflags |= ItemFlags::ITEM_REPORT_ACL;
        }
        // upstream: generator.c:599-606 - the last thing the `statret >= 0` leg
        // does is a lazy `get_xattr(fnamecmp, sxp)` followed by
        // `xattr_diff(file, sxp, 1)`. It runs for every itemized entry, not
        // just for one that was skipped as up to date.
        if self.xattr_itemize_active() && self.dest_xattrs_differ(entry, Some(path)) {
            iflags |= ItemFlags::ITEM_REPORT_XATTR;
        }
        iflags
    }

    /// Whether the `x` column's destination read should run at all.
    ///
    /// `preserve_xattrs` is the only gate upstream places *inside* `itemize()`
    /// (`generator.c:666`); the `itemizing` test sits at each of its call sites
    /// (`generator.c:2730`, `:2873`). `itemizing` is 1 at protocol >= 29
    /// whatever output the client asked for (`generator.c:3257-3258`), and the
    /// difference found here is what makes the generator request the values.
    /// Only a peer too old for iflags, with no local `-i`, skips the
    /// `listxattr`/`getxattr` pair.
    fn xattr_itemize_active(&self) -> bool {
        self.config.flags.xattrs
            && (self.should_emit_itemize() || self.forwards_itemize_to_sender())
    }

    /// Whether the destination's extended attributes differ from the sender's,
    /// for the `ITEM_REPORT_XATTR` (`x`) itemize column.
    ///
    /// Resolves the sender's list from the flist and hands both sides to
    /// [`metadata::dest_xattrs_differ`], the shared comparison that the
    /// local-copy executor also uses. Callers gate this on the `-X` itemize path
    /// so the extra read matches upstream's lazy `get_xattr`, and invoke it
    /// before applying the sender's xattrs so the comparison sees the
    /// pre-transfer destination. A sender with no xattrs differs exactly when
    /// the destination still carries some, which the empty-list case expresses
    /// without a second code path.
    ///
    /// `path` is `None` for upstream's `xattr_diff(file, NULL, 1)`
    /// (`generator.c:662`): there is no destination to read, so the sender's
    /// list is compared against an empty one and the answer is simply "does
    /// the sender carry any xattrs".
    pub(in crate::receiver) fn dest_xattrs_differ(
        &self,
        entry: &FileEntry,
        path: Option<&Path>,
    ) -> bool {
        // upstream: xattrs.c:265-267 - `saw_xattr_filter` is a global consulted
        // on every `rsync_xal_get()` call, so the generator's destination read
        // screens names through the same `x`-modifier rules the sender applied
        // to its side. Without it an excluded name survives on the destination
        // list alone and flips the itemize `x` column upstream leaves clear.
        let filter = self.xattr_name_filter().map(|set| {
            move |name: &str| set.xattr_name_allowed(name, filters::XattrSide::Receiver)
        });
        let opts = self.generator_xattr_opts(filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool));
        let sender = self.resolve_xattr_list(entry).unwrap_or_default();
        match path {
            Some(path) => metadata::dest_xattrs_differ(&sender, path, &opts),
            // upstream: xattrs.c:586-592 - a NULL `sxp` yields `rec_cnt = 0`,
            // so the count test at :605 already decides the answer.
            None => protocol::xattr::xattr_diff(
                &sender,
                &protocol::xattr::XattrList::default(),
                self.checksum_seed,
            ),
        }
    }

    /// Builds the generator-side [`metadata::XattrSendOptions`] used to read the
    /// destination/basis attributes for both the itemize diff and the
    /// abbreviated-value request round-trip.
    ///
    /// Shared by [`Self::dest_xattrs_differ`] and [`Self::build_xattr_request`]
    /// so both read the destination through the identical namespace/filter
    /// screen upstream applies in `get_xattr` via `rsync_xal_get()` (`xattrs.c:266-271`).
    fn generator_xattr_opts<'f>(
        &self,
        filter: Option<&'f dyn Fn(&str) -> bool>,
    ) -> metadata::XattrSendOptions<'f> {
        metadata::XattrSendOptions {
            role: metadata::XattrRole::Generator,
            follow_symlinks: false,
            // upstream: xattrs.c:252 - `user_only = am_sender ? 0 : !am_root`,
            // so a non-root generator sees only the `user.*` namespace here. A
            // `security.*` or `trusted.*` difference it could never store must
            // not raise the itemize `x` column. When a filter is present
            // upstream skips this test entirely (xattrs.c:265-272 are the two
            // arms of one `if`/`else if`), which `read_xattrs_for_wire` honours.
            // `--fake-super` is `am_root == -1`, so it lifts the screen too.
            am_root: self.config.am_root(),
            // upstream: xattrs.c:277 - the strip is gated on `am_sender`, so
            // the generator keeps rsync.%FOO at either level.
            preserve_xattrs: self.config.flags.xattrs_level,
            filter,
            checksum_seed: self.checksum_seed,
        }
    }

    /// Builds the abbreviated-xattr request list for a file about to be
    /// requested from the sender, marking every large value the local basis
    /// cannot satisfy as [`XattrState::Todo`](protocol::xattr::XattrState::Todo).
    ///
    /// Returns `Some(list)` only when at least one entry needs the round-trip;
    /// the caller then sends the request via
    /// [`send_file_request_xattr`](crate::transfer_ops::send_file_request_xattr)
    /// so the sender replies with the full values. Returns `None` when `-X` is
    /// off, the file carries no xattrs, or every abbreviated value already
    /// matches the basis (resolved locally at apply time, exactly as upstream's
    /// `xattr_diff` returning 0 leaves the entry `XSTATE_ABBREV`).
    ///
    /// `basis_path` is the same basis the delta request selected
    /// (`find_basis_file_with_config`), so the diff honours `--fuzzy`,
    /// `--link-dest`, `--compare-dest`, and `--partial-dir` bases in upstream's
    /// priority order. `None` (a brand-new file) compares against an empty list,
    /// marking every abbreviated entry TODO like `xattr_diff(file, NULL, 1)`
    /// (`generator.c:664`).
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:658`,`generator.c:658` - `xattr_diff(file, sxp, 1)` marks
    ///   `XSTATE_TODO`; `generator.c:687` `send_xattr_request()` emits them.
    pub(in crate::receiver) fn build_xattr_request(
        &self,
        entry: &FileEntry,
        basis_path: Option<&Path>,
    ) -> Option<protocol::xattr::XattrList> {
        if !self.config.flags.xattrs {
            return None;
        }
        let mut sender = self.resolve_xattr_list(entry)?;
        // A short-value-only or empty list can never abbreviate, so it never
        // needs a request; skip the basis read entirely.
        if !sender.has_abbreviated() {
            return None;
        }

        let filter = self.xattr_name_filter().map(|set| {
            move |name: &str| set.xattr_name_allowed(name, filters::XattrSide::Receiver)
        });
        let opts = self.generator_xattr_opts(filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool));

        // upstream: xattrs.c:1043 get_xattr_data(fnamecmp, ...) - the diff reads
        // the basis (fnamecmp) file. A missing basis or a read error yields an
        // empty list, so every abbreviated entry is not-same and lands in TODO
        // (the new-file path), never a fatal error.
        let basis = basis_path
            .and_then(|p| metadata::read_xattrs_for_wire(p, &opts).ok())
            .unwrap_or_default();

        if protocol::xattr::mark_xattr_requests(&mut sender, &basis, self.checksum_seed) {
            // upstream: xattrs.c:679-680 - the shared item is done once asked for.
            if let Some(ndx) = entry.xattr_ndx() {
                self.xattr_exchange
                    .borrow_mut()
                    .note_requested(ndx as usize, &sender);
            }
            Some(sender)
        } else {
            None
        }
    }

    /// Whether the `a` column's destination ACL read should run at all.
    ///
    /// Mirrors the two gates upstream places on the ACL leg: `preserve_acls`
    /// inside `itemize()` (`generator.c:647`) and the `itemizing` test at each
    /// call site. Folding both in here keeps the extra `getfacl` off the
    /// no-itemize scan path, matching [`Self::xattr_itemize_active`].
    fn acl_itemize_active(&self) -> bool {
        self.config.flags.acls && self.should_emit_itemize()
    }

    /// Whether the destination's ACL differs from the sender's, for the
    /// `ITEM_REPORT_ACL` (`a`) itemize column.
    ///
    /// Resolves the sender's cached (condensed) access and, for directories,
    /// default ACLs from the flist reader's ACL cache - the same cache the apply
    /// path reads - and hands both sides to [`metadata::dest_acl_differs`], which
    /// reads the pre-transfer destination ACL and probes it exactly as upstream's
    /// `set_acl(NULL, file, sxp, mode)` does (`generator.c:650`,
    /// `acls.c:1390-1420`). Named-entry ids are remapped through the same
    /// cross-host id map the apply path uses (`build_acl_id_mapper`), so the
    /// comparison sees the local ids the receiver would write and an identical
    /// ACL never lights the column.
    ///
    /// An entry with no cached ACL index (`acl_ndx() == None`) yields `None`
    /// sender ACLs, matching upstream's `ndx >= 0` guard: no sender ACL, no `a`.
    pub(in crate::receiver) fn dest_acl_differs(&self, entry: &FileEntry, path: &Path) -> bool {
        let Some(reader) = self.flist_reader_cache.as_ref() else {
            return false;
        };
        let cache = reader.acl_cache();
        let sender_access = entry.acl_ndx().and_then(|ndx| cache.get_access(ndx));
        let sender_default = entry.def_acl_ndx().and_then(|ndx| cache.get_default(ndx));
        if sender_access.is_none() && sender_default.is_none() {
            return false;
        }
        // upstream: acls.c:1430-1452 match_acl_ids() - the cached ACL's named
        // entries are converted to local ids before use. Built per call because
        // the ACL itemize path is off unless `-A` and already dominated by the
        // `getfacl` syscall; the snapshot is otherwise identical to the one the
        // apply path builds once at setup.
        let id_map = self.build_acl_id_mapper();
        metadata::dest_acl_differs(
            path,
            sender_access,
            sender_default,
            entry.mode(),
            entry.is_dir(),
            Some(&id_map),
        )
    }

    /// Emits the upstream size-bound SKIP notice for a candidate whose flist
    /// length is outside the `--min-size`/`--max-size` window, returning `true`
    /// when the entry is filtered out.
    ///
    /// Over max-size is tested before under min-size, matching upstream's
    /// evaluation order. The notice text and `INFO_GTE(SKIP,1)` gate mirror
    /// upstream exactly; below the gate the entry is still skipped silently.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2562-2569` - `"%s is over max-size\n"`
    /// - `generator.c:2570-2576` - `"%s is under min-size\n"`
    pub(in crate::receiver) fn emit_size_bound_skip<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        entry: &FileEntry,
        min_size: Option<u64>,
        max_size: Option<u64>,
    ) -> bool {
        let size = entry.size();
        if let Some(max) = max_size
            && size > max
        {
            if logging::info_gte(logging::InfoFlag::Skip, 1) {
                let name = entry.path().to_string_lossy();
                let _ = self.emit_info_line(writer, &format!("{name} is over max-size\n"));
            }
            return true;
        }
        if let Some(min) = min_size
            && size < min
        {
            if logging::info_gte(logging::InfoFlag::Skip, 1) {
                let name = entry.path().to_string_lossy();
                let _ = self.emit_info_line(writer, &format!("{name} is under min-size\n"));
            }
            return true;
        }
        false
    }

    /// Reports whether a `--dry-run` receive skips `entry` at the `--append`
    /// size gate.
    ///
    /// upstream: generator.c:2743 - the gate runs after a failed quick check
    /// and before the `do_xfers` split, so a dry run plans exactly the files the
    /// real run requests. An up-to-date file stays a candidate so `-ii` still
    /// itemizes it as unchanged.
    fn dry_run_append_skips(&self, dest_dir: &Path, entry: &FileEntry) -> bool {
        let dest_path = dest_dir.join(entry.path());
        let Ok(meta) = fs::metadata(&dest_path).map(fast_io::EntryMetadata::from) else {
            return false;
        };
        let always_checksum = self
            .config
            .flags
            .checksum
            .then(|| self.get_checksum_algorithm());
        meta.is_file()
            && append_skips(meta.len(), entry.size())
            && !quick_check_matches(
                entry,
                &dest_path,
                &meta,
                self.config.flags.ignore_times,
                self.config.file_selection.size_only,
                always_checksum,
                self.config.file_selection.modify_window,
            )
    }

    /// Reports a destination stat that failed for a reason other than ENOENT.
    ///
    /// upstream: generator.c:2699 `rsyserr(FERROR_XFER, stat_errno,
    /// "recv_generator: failed to stat %s", full_fname(fname))`.
    fn report_dest_stat_failure<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        dest_dir: &Path,
        file_path: &Path,
        error: &std::io::Error,
    ) {
        let what = format!(
            "recv_generator: failed to stat {}",
            self.full_fname_in_dest(dest_dir, file_path)
        );
        // upstream: syscall.c:3394-3405 - a confinement refusal prints as ELOOP;
        // EXDEV is oc's internal escape signal.
        let shown = fast_io::refusal_errno::reported_refusal(error);
        let _ = self.emit_generator_error_xfer(writer, &what, shown.as_ref().unwrap_or(error));
    }

    /// Reports the failed stat of every member of `last`'s hard-link group that
    /// waited for a later one, when the last member was not delivered either.
    ///
    /// upstream: generator.c:3019-3052 `handle_skipped_hlink()` runs
    /// `recv_generator()` again for the member that waits.
    fn report_waiting_members<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        last: &FileEntry,
    ) {
        for idx in self.take_waiting_hardlinks(last) {
            let file_path = dest_dir.join(self.file_list[idx].path());
            #[cfg(unix)]
            let stat = super::super::directory::dest_lstat(sandbox, dest_dir, &file_path, false);
            #[cfg(not(unix))]
            let stat = fs::symlink_metadata(&file_path);
            if let Err(error) = stat {
                self.report_dest_stat_failure(writer, dest_dir, &file_path, &error);
            }
        }
    }

    /// Applies the `--existing` / `--ignore-existing` gate to a regular file and
    /// emits the SKIP notice, returning `true` when the file is skipped.
    ///
    /// upstream: generator.c:2165-2220 - tested ahead of every other per-file
    /// skip, so a gated file never reaches the size, `--update` or quick-check
    /// notices.
    fn skip_regular_by_existence_gate<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        entry: &FileEntry,
        dest_dir: &Path,
        file_path: &Path,
        dest_meta: Option<&fast_io::EntryMetadata>,
        metadata_opts: &MetadataOptions,
    ) -> bool {
        if !self.config.file_selection.existing_only && !self.config.file_selection.ignore_existing
        {
            return false;
        }
        // upstream: generator.c:2648 - the gate reads `link_stat()`, so a
        // dangling destination symlink the following stat missed still exists.
        let lstat = dest_meta
            .is_none()
            .then(|| fs::symlink_metadata(file_path).map(fast_io::EntryMetadata::from));
        let (meta, destination) = match (dest_meta, &lstat) {
            (Some(meta), _) => (Some(meta), DestinationEntry::from_metadata(meta)),
            (None, Some(result)) => (result.as_ref().ok(), DestinationEntry::from_lstat(result)),
            (None, None) => (None, DestinationEntry::Missing),
        };
        let Some(skip) = self.existence_skip(entry, destination) else {
            return false;
        };
        self.emit_existence_skip_notice(writer, entry, dest_dir, skip, || {
            meta.map_or("", |meta| {
                self.ignore_existing_suffix(
                    entry,
                    file_path,
                    meta,
                    self.config.flags.ignore_times,
                    self.config.file_selection.size_only,
                    self.config
                        .flags
                        .checksum
                        .then(|| self.get_checksum_algorithm()),
                    self.config.file_selection.modify_window,
                    metadata_opts,
                )
            })
        });
        true
    }

    /// Computes the parenthesised reason suffix for the `--ignore-existing`
    /// `"%s exists%s"` notice.
    ///
    /// Empty unless `INFO_GTE(SKIP,2)`; at SKIP2 it classifies why the existing
    /// destination is being kept, reusing oc's already-computed compare
    /// primitives so the mapping tracks the upstream decision cascade exactly.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2200-2210` - suffix selection cascade (type change ->
    ///   sum/file change -> attr change -> uptodate)
    #[allow(clippy::too_many_arguments)]
    fn ignore_existing_suffix(
        &self,
        entry: &FileEntry,
        dest_path: &Path,
        dest_meta: &fast_io::EntryMetadata,
        ignore_times: bool,
        size_only: bool,
        always_checksum: Option<protocol::ChecksumAlgorithm>,
        modify_window: metadata::ModifyWindow,
        metadata_opts: &MetadataOptions,
    ) -> &'static str {
        if !logging::info_gte(logging::InfoFlag::Skip, 2) {
            return "";
        }
        if !dest_type_matches_source(dest_path, entry) {
            " (type change)"
        } else if !quick_check_matches(
            entry,
            dest_path,
            dest_meta,
            ignore_times,
            size_only,
            always_checksum,
            modify_window,
        ) {
            if always_checksum.is_some() {
                " (sum change)"
            } else {
                " (file change)"
            }
        } else if !metadata_unchanged(entry, metadata_opts, dest_meta, modify_window) {
            " (attr change)"
        } else {
            " (uptodate)"
        }
    }

    /// Applies metadata updates for a file that passed quick-check (no transfer needed).
    ///
    /// This is the hot path for no-change scans at scale. Each guard check
    /// avoids a function call and potential syscalls when the corresponding
    /// feature is disabled.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2726` - `set_file_attrs()` on quick-check match
    /// - `generator.c:2730` - `itemize()` on quick-check match
    #[allow(clippy::too_many_arguments)]
    fn apply_no_change_metadata<W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        dest_dir: &Path,
        flist_idx: usize,
        file_path: &Path,
        entry: &FileEntry,
        stat_meta: &fast_io::EntryMetadata,
        metadata_opts: &MetadataOptions,
        metadata_errors: &mut Vec<(PathBuf, String)>,
        acl_cache: Option<&crate::disk_commit::LiveAclCache>,
        acl_id_map: Option<&metadata::AclIdMapper>,
        emit_itemize: bool,
        unchanged_iflags: u32,
        has_acls: bool,
        needs_metadata_apply: bool,
    ) {
        // upstream: generator.c:2730 - itemize() for an up-to-date file. The
        // attr-comparison flags were computed against the pre-apply dest stat;
        // emit_itemize's own gate drops the row when nothing is significant
        // unless the itemize level requests unchanged rows (generator.c:671-672).
        // A daemon receiver with `transfer logging = yes` itemizes every
        // up-to-date file for its FLOG write even without a client `-i`
        // (upstream receiver.c:870), and a push receiver forwards the row to the
        // client's sender whatever the client asked for (generator.c:3257-3258).
        // The client-visible emit stays on the original gate.
        if emit_itemize || self.forwards_itemize_to_sender() || self.daemon_log_active {
            let iflags = crate::generator::ItemFlags::from_raw(unchanged_iflags);
            // Deferred on the run_pipelined path so an up-to-date file's
            // metadata-only row interleaves with directory and transfer rows in
            // flist-index order at flush time; emitted immediately otherwise.
            let _ = self.emit_or_record_itemize(writer, flist_idx, &iflags, entry);
            self.record_no_transfer_itemize(flist_idx, unchanged_iflags);
        }

        // upstream: generator.c:552 unchanged_attrs() - fast-path check avoids
        // the per-function-call overhead of apply_metadata when all attributes
        // already match. Skip entirely when no preservation flags are active.
        // On a no-change scan this eliminates ownership mapping, permission
        // comparison, and timestamp construction for every file.
        //
        // upstream: generator.c:2024 + 2246 - under --checksum the call carries
        // ATTRS_ACCURATE_TIME, so rsync.c:494 same_mtime() compares nanoseconds
        // exactly and ignores modify_window; a negative window is that test.
        let mtime_window = if self.config.flags.checksum {
            metadata::ModifyWindow::from_secs(-1)
        } else {
            self.config.file_selection.modify_window
        };
        let attrs_flags = if self.config.flags.checksum {
            AttrsFlags::ACCURATE_TIME
        } else {
            AttrsFlags::empty()
        };
        // unchanged_attrs() never compares atime, so the atime leg of
        // set_file_attrs() (rsync.c:765-775) is checked on its own. Its
        // same_time() uses the plain --modify-window, not the -c exact window;
        // under -c ATTRS_ACCURATE_TIME forces the stamp anyway, restoring an
        // atime the checksum read may have moved.
        let attrs_updated = needs_metadata_apply
            && (!metadata_unchanged(entry, metadata_opts, stat_meta, mtime_window)
                || atime_needs_set(
                    entry,
                    metadata_opts,
                    stat_meta,
                    self.config.file_selection.modify_window,
                    attrs_flags,
                ));
        if attrs_updated
            && let Err(e) = apply_metadata_with_attrs_flags(
                file_path,
                entry,
                metadata_opts,
                Some(stat_meta.clone()),
                attrs_flags,
            )
        {
            // upstream: generator.c:2726 set_file_attrs() on a quick-check
            // match; its chown/utimes/chmod arms are rsyserr(FERROR_XFER).
            let _ = self.emit_generator_attrs_failure(writer, dest_dir, &e);
        }

        // upstream: generator.c:2726 passes fnamecmp NULL, so set_file_attrs()
        // skips set_xattr() (rsync.c:739) for an up-to-date file. Differing
        // xattrs carry ITEM_REPORT_XATTR, and the receiver applies them when
        // the sender echoes the item (receiver.c:992-994).
        // upstream: rsync.c:set_file_attrs() -> set_acl() for ACL preservation
        if has_acls
            && let Err(e) = apply_acls_from_receiver_cache(
                file_path,
                entry,
                acl_cache,
                acl_id_map,
                !entry.is_symlink(),
                Some(dest_dir),
                self.config.fake_super,
            )
        {
            metadata_errors.push((file_path.to_path_buf(), e.to_string()));
            return;
        }

        // upstream: rsync.c:868-873 set_file_attrs() - at INFO_GTE(NAME, 2)
        // with ATTRS_REPORT the generator reports every quick-check match:
        // "%s is uptodate" when nothing changed, the bare name when only
        // attributes were retouched. ATTRS_REPORT is suppressed while itemize
        // output is active (generator.c:3259 `stdout_format_has_i ? 0 :
        // ATTRS_REPORT`). The line is FCLIENT, so a server-side generator
        // frames it as MSG_INFO for the client to render and count
        // (log.c rwrite() under am_server).
        //
        // A client-side generator (pull) routes the line through the stamped
        // diagnostic buffer rather than straight to stdout, so it interleaves
        // in production order with the `delta-transmission` notice the same
        // generator emitted at setup (upstream prints that first, at
        // generator.c:3301, before the per-file loop reaches rsync.c:872).
        // Writing directly to stdout here would jump the queue and invert the
        // two, since the setup notice is buffered.
        if !emit_itemize && logging::info_gte(logging::InfoFlag::Name, 2) {
            let name = entry.path().to_string_lossy();
            let suffix = if attrs_updated { "" } else { " is uptodate" };
            if self.config.connection.client_mode {
                info_log!(Name, 2, "{name}{suffix}");
            } else {
                let _ = writer.send_msg_info(format!("{name}{suffix}\n").as_bytes());
            }
        }
    }
}

#[cfg(test)]
mod itemize_order_tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::transfer_seed;

    use protocol::ProtocolVersion;
    use protocol::flist::FileEntry;

    use crate::config::ServerConfig;
    use crate::flags::{InfoFlags, ParsedServerFlags};
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::receiver::stats::TransferStats;
    use crate::role::ServerRole;

    fn handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// A client-mode pull receiver with `-i` (itemize) requested.
    fn itemize_client_config() -> ServerConfig {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-ri".to_owned(),
            flags: ParsedServerFlags {
                recursive: true,
                info_flags: InfoFlags {
                    itemize: true,
                    ..InfoFlags::default()
                },
                ..ParsedServerFlags::default()
            },
            args: vec![OsString::from(".")],
            ..Default::default()
        };
        config.connection.client_mode = true;
        config
    }

    /// A server-mode push receiver with `-i`: the remote end of a push.
    fn itemize_server_config() -> ServerConfig {
        let mut config = itemize_client_config();
        config.connection.client_mode = false;
        config
    }

    /// upstream: generator.c:665-676 - on a push the server-side generator
    /// writes `NDX + write_shortint(iflags)` for a quick-check-matched file
    /// whose attributes still differ; the pushing client's sender renders the
    /// `.f...p.....` row from those wire iflags (sender.c:646-647
    /// `maybe_log_item`). A server receiver that drops the record makes every
    /// metadata-only change invisible under `-i` on a push. A client receiver
    /// writes the same record on a pull (the generator does not ask which role
    /// it has), where the server's sender logs it and echoes it into a
    /// `--write-batch` stream; dropping it there leaves the server's log and
    /// the batch without the row.
    #[cfg(unix)]
    #[test]
    fn candidate_scan_records_metadata_only_wire_row_in_both_roles() {
        use crate::generator::ItemFlags;
        use std::os::unix::fs::PermissionsExt;
        // Each run applies the entry's mode, so each needs its own file.
        let fixture = || {
            let dir = test_support::create_tempdir();
            let path = dir.path().join("f.txt");
            std::fs::write(&path, b"x").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let t = filetime::FileTime::from_unix_time(1_600_000_000, 0);
            test_support::file_times::set_file_times(&path, t, t).unwrap();
            dir
        };
        let mut entry = FileEntry::new_file("f.txt".into(), 1, 0o600);
        entry.set_mtime(1_600_000_000, 0);

        let hs = handshake();
        let run = |client_mode: bool| {
            let dir = fixture();
            let dest = dir.path();
            let mut config = itemize_server_config();
            config.connection.client_mode = client_mode;
            config.flags.times = true;
            config.flags.perms = true;
            let mut ctx = ReceiverContext::new_for_test(&hs, config);
            ctx.file_list = vec![entry.clone()].into();
            let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
            let mut metadata_errors = Vec::new();
            let mut stats = TransferStats::default();
            let files = ctx
                .build_files_to_transfer(
                    &mut writer,
                    dest,
                    #[cfg(unix)]
                    None,
                    &metadata::MetadataOptions::default(),
                    None,
                    &mut metadata_errors,
                    &mut stats,
                    None,
                    None,
                )
                .expect("candidate pass");
            assert!(
                files.is_empty(),
                "a quick-check match must not request a transfer"
            );
            ctx.no_transfer_itemize.borrow().clone()
        };

        assert_eq!(
            run(false),
            vec![(0usize, ItemFlags::ITEM_REPORT_PERMS as u16)],
            "the server-mode candidate scan must record the metadata-only row \
             for the wire; without it the pushing client prints nothing"
        );
        assert_eq!(
            run(true),
            vec![(0usize, ItemFlags::ITEM_REPORT_PERMS as u16)],
            "a client-mode (pull) receiver sends the same record; without it \
             the server's log and a written batch miss the row"
        );
    }

    /// upstream: generator.c:731 `quick_check_ok()` - the mtime quick-check runs
    /// whenever `ignore_times` is off; `-t`/`--times` only decides whether the
    /// mtime is *applied* to the destination, never whether the comparison runs.
    /// A bare `-r` (recursion, no `-t`, no `-I`) over an unchanged tree must
    /// therefore request zero transfers - the same result upstream produces.
    ///
    /// This encodes WHY the divergence mattered: gating on `!preserve_times`
    /// (i.e. `!times || ignore_times`) re-sent every byte of an already-current
    /// tree under a plain `-r`, an invisible efficiency regression because the
    /// on-disk result stayed byte-identical. The matrix below pins each gate to
    /// its own upstream rule so the fix cannot over-correct: `-I` still forces,
    /// `--size-only` still skips on a size match regardless of mtime.
    #[cfg(unix)]
    #[test]
    fn recursive_without_times_still_quick_checks_mtime() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let path = dest.join("f.txt");
        std::fs::write(&path, b"payload").unwrap();
        let matching = filetime::FileTime::from_unix_time(1_600_000_000, 0);
        test_support::file_times::set_file_times(&path, matching, matching).unwrap();

        let mut entry = FileEntry::new_file("f.txt".into(), b"payload".len() as u64, 0o644);
        entry.set_mtime(1_600_000_000, 0);

        let hs = handshake();
        // Returns how many files the generator would request a transfer for,
        // starting from a bare `-r` config the closure may further mutate.
        let requested = |mutate: &dyn Fn(&std::path::Path, &mut ServerConfig)| -> usize {
            let mut config = itemize_client_config();
            config.flags.times = false;
            config.flags.ignore_times = false;
            config.flags.perms = false;
            config.file_selection.size_only = false;
            mutate(&path, &mut config);
            let mut ctx = ReceiverContext::new_for_test(&hs, config);
            ctx.file_list = vec![entry.clone()].into();
            let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
            let mut metadata_errors = Vec::new();
            let mut stats = TransferStats::default();
            ctx.build_files_to_transfer(
                &mut writer,
                dest,
                #[cfg(unix)]
                None,
                &metadata::MetadataOptions::default(),
                None,
                &mut metadata_errors,
                &mut stats,
                None,
                None,
            )
            .expect("candidate pass")
            .len()
        };

        // Bare `-r`, size+mtime match -> skip (upstream requests 0). Pre-fix oc
        // forced a transfer here because `!preserve_times` was true without -t.
        assert_eq!(
            requested(&|_, _| {}),
            0,
            "-r without -t must skip an unchanged (size+mtime) file"
        );

        // `-I`/--ignore-times is the sole flag that forces a transfer on a match.
        assert_eq!(
            requested(&|_, config| config.flags.ignore_times = true),
            1,
            "-I must force the transfer despite matching size+mtime"
        );

        // --size-only skips on a size match even when the mtime differs, which
        // distinguishes it from the plain mtime gate (which would transfer).
        assert_eq!(
            requested(&|p, config| {
                config.file_selection.size_only = true;
                let stale = filetime::FileTime::from_unix_time(1_500_000_000, 0);
                test_support::file_times::set_file_times(p, stale, stale).unwrap();
            }),
            0,
            "--size-only skips on a size match regardless of mtime"
        );

        // Restore the matching mtime the size-only case perturbed, then confirm
        // the plain mtime gate DOES transfer when only the mtime differs - so the
        // -r skip above is genuinely the size+mtime match, not a dead gate.
        test_support::file_times::set_file_times(&path, matching, matching).unwrap();
        assert_eq!(
            requested(&|p, _| {
                let stale = filetime::FileTime::from_unix_time(1_500_000_000, 0);
                test_support::file_times::set_file_times(p, stale, stale).unwrap();
            }),
            1,
            "-r with a differing mtime (same size) must transfer"
        );
    }

    /// upstream: generator.c:2024 + 2246 - under `--checksum` the up-to-date
    /// path calls `set_file_attrs()` with `ATTRS_ACCURATE_TIME`, so
    /// rsync.c:494 `same_mtime()` compares the nanoseconds exactly instead of
    /// through the whole-second `modify_window` test.
    ///
    /// Why it matters: below protocol 31 the file list carries no nanoseconds,
    /// so a content-identical `.123456789` destination differs from the
    /// sender's whole-second mtime only below the second. Upstream 3.2.7+
    /// stamps it to `.000000000`; a whole-second fast path leaves it alone and
    /// the two receivers disagree on the resulting tree. Without `-c` the
    /// window test still governs, so the destination must stay untouched.
    #[cfg(unix)]
    #[test]
    fn checksum_match_sets_mtime_with_nanosecond_accuracy() {
        use std::os::unix::fs::MetadataExt;

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let path = dest.join("identical");
        let content = b"same\n";

        let mut hasher =
            crate::delta_apply::ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        hasher.update(content);
        let mut digest = [0u8; crate::delta_apply::ChecksumVerifier::MAX_DIGEST_LEN];
        let len = hasher.finalize_into(&mut digest);

        let mut entry = FileEntry::new_file("identical".into(), content.len() as u64, 0o644);
        entry.set_mtime(1_700_000_000, 0);
        entry.set_checksum(digest[..len].to_vec());

        let hs = handshake();
        let dest_nsec_after = |checksum: bool| -> i64 {
            std::fs::write(&path, content).unwrap();
            let t = filetime::FileTime::from_unix_time(1_700_000_000, 123_456_789);
            test_support::file_times::set_file_times(&path, t, t).unwrap();
            let mut config = itemize_client_config();
            config.flags.times = true;
            config.flags.checksum = checksum;
            let mut ctx = ReceiverContext::new_for_test(&hs, config);
            ctx.file_list = vec![entry.clone()].into();
            let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
            let mut metadata_errors = Vec::new();
            let mut stats = TransferStats::default();
            let files = ctx
                .build_files_to_transfer(
                    &mut writer,
                    dest,
                    #[cfg(unix)]
                    None,
                    &metadata::MetadataOptions::default(),
                    None,
                    &mut metadata_errors,
                    &mut stats,
                    None,
                    None,
                )
                .expect("candidate pass");
            assert!(files.is_empty(), "an identical file must not transfer");
            std::fs::metadata(&path).unwrap().mtime_nsec()
        };

        assert_eq!(
            dest_nsec_after(true),
            0,
            "-c must stamp the sender's exact mtime on an identical file"
        );
        assert_eq!(
            dest_nsec_after(false),
            123_456_789,
            "without -c the whole-second window leaves the mtime untouched"
        );
    }

    /// Sender atime used by the `-U` fast-path tests. Older than the mtime so
    /// a relatime-style mount bumps it on the next read.
    #[cfg(unix)]
    const SENDER_ATIME: i64 = 1_600_000_000;
    #[cfg(unix)]
    const IDENTICAL_MTIME: i64 = 1_700_000_000;

    /// Returns `true` when the tempdir honours an explicit atime and a plain
    /// read then moves it - the conditions under which the `-c` checksum read
    /// can clobber a preserved atime.
    #[cfg(unix)]
    fn tempdir_read_bumps_atime(dir: &std::path::Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let probe = dir.join("atime-probe");
        std::fs::write(&probe, b"probe").unwrap();
        let old = filetime::FileTime::from_unix_time(SENDER_ATIME, 0);
        let mtime = filetime::FileTime::from_unix_time(IDENTICAL_MTIME, 0);
        test_support::file_times::set_file_times(&probe, old, mtime).unwrap();
        let set_ok = std::fs::metadata(&probe).unwrap().atime() == SENDER_ATIME;
        let _ = std::fs::read(&probe).unwrap();
        let bumped = std::fs::metadata(&probe).unwrap().atime() != SENDER_ATIME;
        std::fs::remove_file(&probe).unwrap();
        set_ok && bumped
    }

    /// Runs one content-identical file through the receiver's up-to-date fast
    /// path with `-U` and returns the destination's resulting atime as
    /// `(secs, nsec)`. `dest_atime` seeds the destination; `times` selects
    /// `-t`; `checksum` selects `-c`.
    #[cfg(unix)]
    fn fast_path_atime(
        dest_atime: (i64, u32),
        entry_atime: i64,
        times: bool,
        checksum: bool,
    ) -> (i64, i64) {
        use std::os::unix::fs::MetadataExt;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("identical");
        let content = b"same\n";
        std::fs::write(&path, content).unwrap();
        test_support::file_times::set_file_times(
            &path,
            filetime::FileTime::from_unix_time(dest_atime.0, dest_atime.1),
            filetime::FileTime::from_unix_time(IDENTICAL_MTIME, 0),
        )
        .unwrap();

        let mut hasher =
            crate::delta_apply::ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        hasher.update(content);
        let mut digest = [0u8; crate::delta_apply::ChecksumVerifier::MAX_DIGEST_LEN];
        let len = hasher.finalize_into(&mut digest);
        let mut entry = FileEntry::new_file("identical".into(), content.len() as u64, 0o644);
        entry.set_mtime(IDENTICAL_MTIME, 0);
        entry.set_atime(entry_atime);
        entry.set_checksum(digest[..len].to_vec());

        let hs = handshake();
        let mut config = itemize_client_config();
        config.flags.times = times;
        config.flags.atimes = true;
        config.flags.checksum = checksum;
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![entry].into();
        let opts = metadata::MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_times(times)
            .preserve_atimes(true);
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let files = ctx
            .build_files_to_transfer(
                &mut writer,
                dir.path(),
                None,
                &opts,
                None,
                &mut Vec::new(),
                &mut TransferStats::default(),
                None,
                None,
            )
            .expect("candidate pass");
        assert!(files.is_empty(), "an identical file must not transfer");
        let meta = std::fs::metadata(&path).unwrap();
        (meta.atime(), meta.atime_nsec())
    }

    /// upstream: generator.c:2024 + 2246 - a `-c` match calls set_file_attrs()
    /// with ATTRS_ACCURATE_TIME, so rsync.c:768 re-stamps the sender's atime
    /// even when the pre-checksum stat already matched. The checksum read of
    /// the destination moves its atime; without the forced stamp `-cU` leaves
    /// the preserved atime clobbered by oc's own read.
    #[cfg(unix)]
    #[test]
    fn checksum_match_restamps_atime_moved_by_the_checksum_read() {
        let probe_dir = test_support::create_tempdir();
        if !tempdir_read_bumps_atime(probe_dir.path()) {
            eprintln!("skipping: this filesystem does not move atime on read");
            return;
        }
        for times in [true, false] {
            assert_eq!(
                fast_path_atime((SENDER_ATIME, 0), SENDER_ATIME, times, true),
                (SENDER_ATIME, 0),
                "-cU (times={times}) must restore the sender's atime after the read"
            );
        }
    }

    /// upstream: rsync.c:768-772 - under ATTRS_ACCURATE_TIME the atime is set
    /// to the sender's whole second with nanoseconds 0, whether the difference
    /// was sub-second or whole seconds, and whether or not `-t` is active
    /// (rsync.c:749-750 skips only the mtime without `-t`).
    #[cfg(unix)]
    #[test]
    fn checksum_match_restamps_atime_to_whole_seconds() {
        for times in [true, false] {
            for dest in [(SENDER_ATIME, 500_000_000), (SENDER_ATIME - 100, 0)] {
                assert_eq!(
                    fast_path_atime(dest, SENDER_ATIME, times, true),
                    (SENDER_ATIME, 0),
                    "-cU times={times} dest={dest:?}"
                );
            }
        }
    }

    /// upstream: rsync.c:753-755 - without `-t` only ATTRS_SKIP_MTIME is set;
    /// `-U` still stamps an atime that differs by whole seconds.
    #[cfg(unix)]
    #[test]
    fn atime_is_stamped_without_times() {
        assert_eq!(
            fast_path_atime((SENDER_ATIME - 100, 0), SENDER_ATIME, false, false),
            (SENDER_ATIME, 0)
        );
    }

    /// upstream: rsync.c:768 - without `-c` the atime compare is
    /// `same_time(st_atime, 0, file_atime, 0)`, whole seconds only, so a
    /// sub-second-only difference is left exactly as it is.
    #[cfg(unix)]
    #[test]
    fn subsecond_atime_difference_is_left_untouched_without_checksum() {
        for times in [true, false] {
            assert_eq!(
                fast_path_atime((SENDER_ATIME, 500_000_000), SENDER_ATIME, times, false),
                (SENDER_ATIME, 500_000_000),
                "-U times={times}"
            );
        }
    }

    /// upstream: generator.c:670-672 - `iflags &= 0xffff` puts the full low
    /// word on the wire, but the record is only emitted when a significant
    /// flag survives (or `-ii` / `-vv` force unchanged rows), and this
    /// no-trailing-fields path must never advertise `ITEM_BASIS_TYPE_FOLLOWS`
    /// or `ITEM_XNAME_FOLLOWS` - the peer's sender would block reading a basis
    /// byte or xname vstring that never arrives. `ITEM_REPORT_XATTR` stays,
    /// because the xattr request follows the row (`generator.c:682-687`), and
    /// it alone keeps the row.
    #[test]
    fn record_no_transfer_itemize_strips_framing_and_gates_significance() {
        use crate::generator::ItemFlags;

        let hs = handshake();
        let ctx = ReceiverContext::new_for_test(&hs, itemize_server_config());
        ctx.record_no_transfer_itemize(
            2,
            ItemFlags::ITEM_REPORT_PERMS
                | ItemFlags::ITEM_BASIS_TYPE_FOLLOWS
                | ItemFlags::ITEM_XNAME_FOLLOWS,
        );
        ctx.record_no_transfer_itemize(3, 0);
        assert_eq!(
            ctx.no_transfer_itemize.borrow().as_slice(),
            &[(2usize, ItemFlags::ITEM_REPORT_PERMS as u16)],
            "framing bits are stripped and an all-clear record is dropped"
        );

        let mut xattrs = itemize_server_config();
        xattrs.flags.xattrs = true;
        let ctx = ReceiverContext::new_for_test(&hs, xattrs);
        ctx.record_no_transfer_itemize(2, ItemFlags::ITEM_REPORT_XATTR);
        assert_eq!(
            ctx.no_transfer_itemize.borrow().as_slice(),
            &[(2usize, ItemFlags::ITEM_REPORT_XATTR as u16)],
            "with -X an xattr-only row goes out, so the sender returns the values"
        );

        let mut ii = itemize_server_config();
        ii.flags.info_flags.itemize_unchanged = true;
        let ctx = ReceiverContext::new_for_test(&hs, ii);
        ctx.record_no_transfer_itemize(3, 0);
        assert_eq!(
            ctx.no_transfer_itemize.borrow().as_slice(),
            &[(3usize, 0u16)],
            "-ii (stdout_format_has_i > 1) keeps the unchanged record"
        );
    }

    /// upstream: generator.c:620-622. Under `--atimes` (`-U`), an otherwise
    /// up-to-date regular file whose source atime differs from the destination's
    /// still itemizes an `ITEM_REPORT_ATIME` (`u`) row. Without `-U` the same
    /// atime difference is invisible, and matching mtimes must not add
    /// `ITEM_REPORT_TIME`. Regression guard for a receiver path that omitted the
    /// atime comparison, so remote `-a -U -i` printed no row where upstream emits
    /// `.f......u..`.
    ///
    /// Gated to unix: the atime comparison in `itemize_existing_flags` lives in
    /// a `#[cfg(unix)]` block (it reads `MetadataExt::atime`), matching the
    /// perms/owner/group report bits, so the reported flag only exists on unix.
    #[cfg(unix)]
    #[test]
    fn itemize_existing_flags_reports_atime_only_under_dash_u() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"x").unwrap();
        // Destination: mtime matches the entry, atime does not.
        test_support::file_times::set_file_times(
            &path,
            filetime::FileTime::from_unix_time(1_600_000_000, 0),
            filetime::FileTime::from_unix_time(1_700_000_000, 0),
        )
        .unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();

        let mut entry = FileEntry::new_file("f.txt".into(), 1, 0o644);
        entry.set_mtime(1_700_000_000, 0);
        entry.set_atime(1_650_000_000);

        let hs = handshake();

        let mut with_u = itemize_client_config();
        with_u.flags.times = true;
        with_u.flags.atimes = true;
        let ctx = ReceiverContext::new_for_test(&hs, with_u);
        let flags = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            flags & ItemFlags::ITEM_REPORT_ATIME != 0,
            "atime row missing under -U: {flags:#06x}"
        );
        assert!(
            flags & ItemFlags::ITEM_REPORT_TIME == 0,
            "matching mtime must not set ITEM_REPORT_TIME: {flags:#06x}"
        );

        let mut without_u = itemize_client_config();
        without_u.flags.times = true;
        without_u.flags.atimes = false;
        let ctx = ReceiverContext::new_for_test(&hs, without_u);
        let flags =
            ctx.itemize_existing_flags(&entry, &path, Some(&fast_io::EntryMetadata::from(meta)), 0);
        assert!(
            flags & ItemFlags::ITEM_REPORT_ATIME == 0,
            "atime row must be gated on --atimes: {flags:#06x}"
        );
    }

    /// upstream: generator.c:615-619. REPORT_TIME is a two-branch ternary. The
    /// `!keep_time` branch is what makes a plain `rsync -i` (no `--times`)
    /// print `>f..T......` for every transferred file: the receiver is about to
    /// leave the destination mtime at "now", so the time column reports a
    /// change even though nothing was compared.
    ///
    /// Why it matters: without this branch the `T` glyph is unreachable on the
    /// receiver, so `-i` without `-t` silently under-reports. Verified against
    /// rsync 3.4.4, which prints `>f.sT......` where oc printed `>f.s.......`.
    ///
    /// The branch must stay inert for a metadata-only row (`base == 0`, no
    /// ITEM_TRANSFER / ITEM_LOCAL_CHANGE) - upstream's first conjunct - and must
    /// not fire when `--times` is on and the mtimes agree.
    #[test]
    fn itemize_existing_flags_reports_time_without_times_on_transfer() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"x").unwrap();
        test_support::file_times::set_file_times(
            &path,
            filetime::FileTime::from_unix_time(1_600_000_000, 0),
            filetime::FileTime::from_unix_time(1_600_000_000, 0),
        )
        .unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();

        // Source mtime deliberately equals the destination's, so the
        // `keep_time` branch can never be the reason the bit appears.
        let mut entry = FileEntry::new_file("f.txt".into(), 1, 0o644);
        entry.set_mtime(1_600_000_000, 0);

        let hs = handshake();

        let mut no_times = itemize_client_config();
        no_times.flags.times = false;
        let ctx = ReceiverContext::new_for_test(&hs, no_times);

        let transfer = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            ItemFlags::ITEM_TRANSFER,
        );
        assert!(
            transfer & ItemFlags::ITEM_REPORT_TIME != 0,
            "a transfer without --times must report the time as changed: {transfer:#06x}"
        );

        let local = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            ItemFlags::ITEM_LOCAL_CHANGE,
        );
        assert!(
            local & ItemFlags::ITEM_REPORT_TIME != 0,
            "ITEM_LOCAL_CHANGE is the second half of upstream's first conjunct: {local:#06x}"
        );

        let metadata_only = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            metadata_only & ItemFlags::ITEM_REPORT_TIME == 0,
            "an attribute-only row is neither a transfer nor a local change: {metadata_only:#06x}"
        );

        // With --times the `keep_time` branch governs, and the mtimes agree.
        let mut with_times = itemize_client_config();
        with_times.flags.times = true;
        let ctx = ReceiverContext::new_for_test(&hs, with_times);
        let kept = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta)),
            ItemFlags::ITEM_TRANSFER,
        );
        assert!(
            kept & ItemFlags::ITEM_REPORT_TIME == 0,
            "--times with equal mtimes must leave the time column clear: {kept:#06x}"
        );
    }

    /// upstream: generator.c:599-606 (`statret >= 0`) and :662-664
    /// (`statret < 0`). Both legs of `itemize()` compare xattrs, so the `x`
    /// column belongs on the *transfer* seed as much as on the up-to-date row.
    ///
    /// Why it matters: the comparison used to live at the quick-check skip site
    /// alone, so `x` could only ever appear on a file that was NOT transferred.
    /// A file whose data and xattrs both changed printed `>f.s.......` where
    /// upstream prints `>f.s......x`.
    ///
    /// Linux-only: macOS attaches `com.apple.provenance` to every file, which
    /// the sender and the generator-side read do not currently agree on (a
    /// separate, pre-existing defect in the shared comparison), so the
    /// destination-read half of this assertion is not stable there.
    #[cfg(target_os = "linux")]
    #[test]
    fn itemize_existing_flags_reports_xattr_on_a_transfer() {
        use crate::generator::ItemFlags;
        use protocol::xattr::{XattrEntry, XattrList};

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"x").unwrap();
        // The destination carries an xattr; the sender entry carries none, so
        // upstream's `xattr_diff` reports a differing count.
        let list = XattrList::with_entries(vec![XattrEntry::new(
            b"user.itemize".to_vec(),
            b"v".to_vec(),
        )]);
        if metadata::apply_xattrs_from_list(
            &path,
            &list,
            true,
            None,
            None,
            None,
            protocol::AmRoot::Unprivileged,
        )
        .is_err()
        {
            // A filesystem without user-namespace xattr support cannot
            // exercise the comparison; skip rather than assert a false pass.
            return;
        }
        let meta = std::fs::symlink_metadata(&path).unwrap();

        let mut entry = FileEntry::new_file("f.txt".into(), 1, 0o644);
        entry.set_mtime(1_600_000_000, 0);

        let hs = handshake();
        let mut with_x = itemize_client_config();
        with_x.flags.times = true;
        with_x.flags.xattrs = true;
        let ctx = ReceiverContext::new_for_test(&hs, with_x);

        let transfer = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            ItemFlags::ITEM_TRANSFER,
        );
        assert!(
            transfer & ItemFlags::ITEM_REPORT_XATTR != 0,
            "a transferred file with differing xattrs must report `x`: {transfer:#06x}"
        );

        let skipped = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            skipped & ItemFlags::ITEM_REPORT_XATTR != 0,
            "the up-to-date row must keep reporting `x`: {skipped:#06x}"
        );

        // Without -X the destination is never read and the column stays clear.
        let mut without_x = itemize_client_config();
        without_x.flags.times = true;
        without_x.flags.xattrs = false;
        let ctx = ReceiverContext::new_for_test(&hs, without_x);
        let off = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta)),
            ItemFlags::ITEM_TRANSFER,
        );
        assert!(
            off & ItemFlags::ITEM_REPORT_XATTR == 0,
            "the `x` column is gated on --xattrs: {off:#06x}"
        );
    }

    /// upstream: generator.c:631-641. The permission compare is an
    /// `if (preserve_perms) ... else if (preserve_executability ...)`, so `-E`
    /// without `-p` reports `p` only when the *executability* changes - the
    /// only bit the receiver is going to copy.
    ///
    /// Why it matters: oc tested `preserve_perms` alone, so `-tE` never
    /// produced a `p` column at all; rsync 3.4.4 prints `.f...p..... f` when
    /// the exec bit differs and nothing when only the other mode bits do.
    #[cfg(unix)]
    #[test]
    fn perms_column_follows_the_executability_leg_without_dash_p() {
        use crate::generator::ItemFlags;
        use std::os::unix::fs::PermissionsExt;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();

        let hs = handshake();
        let mut dash_e = itemize_client_config();
        dash_e.flags.times = true;
        dash_e.flags.perms = false;
        dash_e.flags.preserve_executability = true;
        let ctx = ReceiverContext::new_for_test(&hs, dash_e);

        let mut executable = FileEntry::new_file("f.txt".into(), 1, 0o755);
        executable.set_mtime(1_600_000_000, 0);
        let flipped = ctx.itemize_existing_flags(
            &executable,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            flipped & ItemFlags::ITEM_REPORT_PERMS != 0,
            "-E reports a change in executability: {flipped:#06x}"
        );

        // Same executability, different other bits: nothing -E would copy.
        let mut same_exec = FileEntry::new_file("f.txt".into(), 1, 0o640);
        same_exec.set_mtime(1_600_000_000, 0);
        let unchanged = ctx.itemize_existing_flags(
            &same_exec,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            unchanged & ItemFlags::ITEM_REPORT_PERMS == 0,
            "-E must ignore mode bits it does not copy: {unchanged:#06x}"
        );

        // -p takes the other branch and compares all CHMOD_BITS.
        let mut with_p = itemize_client_config();
        with_p.flags.times = true;
        with_p.flags.perms = true;
        let ctx = ReceiverContext::new_for_test(&hs, with_p);
        let full = ctx.itemize_existing_flags(
            &same_exec,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            full & ItemFlags::ITEM_REPORT_PERMS != 0,
            "-p compares every CHMOD bit: {full:#06x}"
        );

        // Neither flag: no permission comparison at all.
        let mut neither = itemize_client_config();
        neither.flags.times = true;
        let ctx = ReceiverContext::new_for_test(&hs, neither);
        let off = ctx.itemize_existing_flags(
            &executable,
            &path,
            Some(&fast_io::EntryMetadata::from(meta)),
            0,
        );
        assert!(
            off & ItemFlags::ITEM_REPORT_PERMS == 0,
            "without -p or -E the `p` column stays clear: {off:#06x}"
        );
    }

    /// upstream: generator.c:644-645 + uidlist.c:317. FLAG_SKIP_GROUP is
    /// stamped on any group a non-root process does not belong to, and the
    /// itemize test is `!(file->flags & FLAG_SKIP_GROUP)`.
    ///
    /// Why it matters: an unprivileged pull of a root:wheel file reported
    /// `.f.....g...` in oc for a group it could never set; rsync 3.4.4 prints
    /// no row. Verified against a real `/usr/share/dict/propernames` (gid 0)
    /// pull with the destination chgrp'd to a group the user does belong to.
    ///
    /// Running as root makes every group settable, so the negative half only
    /// means something unprivileged; it is skipped under root rather than
    /// asserted vacuously.
    #[cfg(unix)]
    #[test]
    fn group_column_skips_a_group_the_process_cannot_set() {
        use crate::generator::ItemFlags;
        use std::os::unix::fs::MetadataExt;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"x").unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();

        let hs = handshake();
        let mut config = itemize_client_config();
        config.flags.times = true;
        config.flags.group = true;
        let ctx = ReceiverContext::new_for_test(&hs, config);

        // A gid the process can set: its own, made to differ from the
        // destination's by picking a different member group when possible.
        let dest_gid = meta.gid();
        let mut settable = FileEntry::new_file("f.txt".into(), 1, 0o644);
        settable.set_mtime(1_600_000_000, 0);
        settable.set_gid(dest_gid.wrapping_add(1));
        if metadata::group_is_settable(dest_gid.wrapping_add(1), metadata::am_root()) {
            let flags = ctx.itemize_existing_flags(
                &settable,
                &path,
                Some(&fast_io::EntryMetadata::from(meta.clone())),
                0,
            );
            assert!(
                flags & ItemFlags::ITEM_REPORT_GROUP != 0,
                "a settable, differing group reports `g`: {flags:#06x}"
            );
        }

        if metadata::am_root() {
            return;
        }
        // gid 0 (wheel/root) is not a supplementary group of an ordinary user.
        if !metadata::group_is_settable(0, metadata::am_root()) && dest_gid != 0 {
            let mut unsettable = FileEntry::new_file("f.txt".into(), 1, 0o644);
            unsettable.set_mtime(1_600_000_000, 0);
            unsettable.set_gid(0);
            let flags = ctx.itemize_existing_flags(
                &unsettable,
                &path,
                Some(&fast_io::EntryMetadata::from(meta)),
                0,
            );
            assert!(
                flags & ItemFlags::ITEM_REPORT_GROUP == 0,
                "FLAG_SKIP_GROUP suppresses `g` for a group the process cannot \
                 set: {flags:#06x}"
            );
        }
    }

    /// upstream: generator.c:597-601. `keep_time` is type-gated, not simply
    /// `preserve_mtimes`: under `--omit-dir-times` a directory and under
    /// `--omit-link-times` a symlink drop to the `!keep_time` branch, because
    /// the receiver is not going to set that type's mtime at all.
    ///
    /// Why it matters: oc compared the mtime for every type, so `-tO` printed
    /// `.d..t...... sub/` for a directory whose mtime differs while rsync 3.4.4
    /// prints nothing.
    #[test]
    fn keep_time_is_gated_per_type_by_omit_dir_and_link_times() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("sub");
        std::fs::create_dir(&path).unwrap();
        test_support::file_times::set_file_mtime(
            &path,
            filetime::FileTime::from_unix_time(1_600_000_000, 0),
        )
        .unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();

        let mut entry = FileEntry::new_directory("sub".into(), 0o755);
        entry.set_mtime(1_700_000_000, 0);

        let hs = handshake();

        let mut plain = itemize_client_config();
        plain.flags.times = true;
        let ctx = ReceiverContext::new_for_test(&hs, plain);
        let reported = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            reported & ItemFlags::ITEM_REPORT_TIME != 0,
            "a directory mtime difference is reported under plain -t: {reported:#06x}"
        );

        let mut omit_dirs = itemize_client_config();
        omit_dirs.flags.times = true;
        omit_dirs.flags.omit_dir_times = true;
        let ctx = ReceiverContext::new_for_test(&hs, omit_dirs);
        let omitted = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            omitted & ItemFlags::ITEM_REPORT_TIME == 0,
            "-O drops the directory to the !keep_time branch, and base == 0 \
             there is neither a transfer nor a local change: {omitted:#06x}"
        );

        // --omit-link-times must not affect a directory.
        let mut omit_links = itemize_client_config();
        omit_links.flags.times = true;
        omit_links.flags.omit_link_times = true;
        let ctx = ReceiverContext::new_for_test(&hs, omit_links);
        let unaffected =
            ctx.itemize_existing_flags(&entry, &path, Some(&fast_io::EntryMetadata::from(meta)), 0);
        assert!(
            unaffected & ItemFlags::ITEM_REPORT_TIME != 0,
            "-J is symlink-only and must leave the directory comparison alone: {unaffected:#06x}"
        );
    }

    /// upstream: generator.c:465-472 + util1.c:1867-1877. `mtime_differs()` is
    /// `!same_time(...)`, so the mtime comparison honours `--modify-window`
    /// (and, for a negative window, nanoseconds). oc used a raw `!=` on whole
    /// seconds and so reported `t` for a difference the user asked it to
    /// tolerate: `-t --modify-window=200` on files two minutes apart printed
    /// `.f..t...... f` where rsync 3.4.4 prints nothing.
    #[test]
    fn mtime_comparison_honours_the_modify_window() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"x").unwrap();
        test_support::file_times::set_file_mtime(
            &path,
            filetime::FileTime::from_unix_time(1_600_000_000, 500),
        )
        .unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();

        let mut entry = FileEntry::new_file("f.txt".into(), 1, 0o644);
        entry.set_mtime(1_600_000_120, 900);

        let hs = handshake();
        let mut config = itemize_client_config();
        config.flags.times = true;

        let ctx = ReceiverContext::new_for_test(&hs, config.clone());
        let outside = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            outside & ItemFlags::ITEM_REPORT_TIME != 0,
            "120s apart with a zero window is a difference: {outside:#06x}"
        );

        config.file_selection.modify_window = metadata::ModifyWindow::from_secs(200);
        let ctx = ReceiverContext::new_for_test(&hs, config.clone());
        let inside = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            inside & ItemFlags::ITEM_REPORT_TIME == 0,
            "a 200s window tolerates a 120s difference: {inside:#06x}"
        );

        // upstream: util1.c:1699 - a negative window compares nanoseconds too,
        // which a whole-second `!=` could never express.
        entry.set_mtime(1_600_000_000, 900);
        config.file_selection.modify_window = metadata::ModifyWindow::from_secs(-1);
        let ctx = ReceiverContext::new_for_test(&hs, config);
        let nsec =
            ctx.itemize_existing_flags(&entry, &path, Some(&fast_io::EntryMetadata::from(meta)), 0);
        assert!(
            nsec & ItemFlags::ITEM_REPORT_TIME != 0,
            "a negative window makes the nsec difference significant: {nsec:#06x}"
        );
    }

    /// upstream: generator.c:618-623. Under `--crtimes` the row reports the
    /// destination's creation time against the sender's through `same_time()`.
    ///
    /// Why it matters: the `n` glyph (log.c:1043) was rendered but never
    /// produced on a network receive, so `-N -i` printed `.f.........` where
    /// upstream prints `.f......n..`. The column is gated on `--crtimes`: a run
    /// without it must never surface a birth-time difference.
    #[test]
    fn itemize_existing_flags_reports_crtime_only_under_dash_n() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"x").unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let Ok(created) = meta.created() else {
            // No birth time on this filesystem; upstream's get_create_time
            // would return 0 here too, so there is nothing to compare.
            return;
        };
        let created_secs = created
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        let mut entry = FileEntry::new_file("f.txt".into(), 1, 0o644);
        entry.set_mtime(1_600_000_000, 0);
        // Mirror the destination's mtime so only the crtime can differ.
        let hs = handshake();
        let mut with_n = itemize_client_config();
        with_n.flags.times = false;
        with_n.flags.crtimes = true;

        entry.set_crtime(created_secs + 86_400);
        let ctx = ReceiverContext::new_for_test(&hs, with_n);
        let differs = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            differs & ItemFlags::ITEM_REPORT_CRTIME != 0,
            "a differing crtime must report `n` under --crtimes: {differs:#06x}"
        );

        entry.set_crtime(created_secs);
        let same = ctx.itemize_existing_flags(
            &entry,
            &path,
            Some(&fast_io::EntryMetadata::from(meta.clone())),
            0,
        );
        assert!(
            same & ItemFlags::ITEM_REPORT_CRTIME == 0,
            "an equal crtime must leave `n` clear: {same:#06x}"
        );

        entry.set_crtime(created_secs + 86_400);
        let mut without_n = itemize_client_config();
        without_n.flags.crtimes = false;
        let ctx = ReceiverContext::new_for_test(&hs, without_n);
        let off =
            ctx.itemize_existing_flags(&entry, &path, Some(&fast_io::EntryMetadata::from(meta)), 0);
        assert!(
            off & ItemFlags::ITEM_REPORT_CRTIME == 0,
            "the `n` column is gated on --crtimes: {off:#06x}"
        );
    }

    /// upstream: generator.c:2874-2876. `--checksum` seeds every transfer with
    /// `ITEM_REPORT_CHANGE`, because the checksum - not the mtime - is what
    /// decided the file changed, so `rsync -rtci` prints `>fc........`.
    ///
    /// The live pass and the `--dry-run` planner share this seed, so `-i` and
    /// `-ni` cannot disagree about the `c` glyph.
    #[test]
    fn transfer_seed_carries_change_only_under_checksum() {
        use crate::generator::ItemFlags;

        assert_eq!(
            transfer_seed(true),
            ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_REPORT_CHANGE
        );
        assert_eq!(transfer_seed(false), ItemFlags::ITEM_TRANSFER);
    }

    /// upstream: generator.c:661-665. The negative-statret leg runs
    /// `xattr_diff(file, NULL, 1)` before adding ITEM_IS_NEW, and a NULL `sxp`
    /// means an empty receiver list (xattrs.c:586-592). A sender entry with no
    /// xattrs must therefore leave the `x` column clear - otherwise every
    /// brand-new file under `-X` would print `x` instead of `+`.
    #[test]
    fn itemize_existing_flags_absent_dest_reports_xattr_only_when_the_sender_has_some() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let path = dir.path().join("absent.txt");
        let entry = FileEntry::new_file("absent.txt".into(), 1, 0o644);

        let hs = handshake();
        let mut with_x = itemize_client_config();
        with_x.flags.xattrs = true;
        let ctx = ReceiverContext::new_for_test(&hs, with_x);

        let flags = ctx.itemize_existing_flags(&entry, &path, None, ItemFlags::ITEM_TRANSFER);
        assert_eq!(
            flags,
            ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_IS_NEW,
            "an absent destination with no sender xattrs is ITEM_IS_NEW alone: {flags:#06x}"
        );
    }

    /// upstream: generator.c:2538-2539 itemizes a node it creates from
    /// `ITEM_LOCAL_CHANGE | ITEM_REPORT_CHANGE`, and a dry run sends the same
    /// word (measured: 3.5.2 writes 0x6002 for a new FIFO under `-n`). The
    /// sender renders the row from it, so a missing bit changes what a push
    /// client prints.
    #[test]
    fn dry_run_new_special_file_carries_the_change_report() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let entry = FileEntry::new_fifo("fifo".into(), 0o644);
        let hs = handshake();
        let ctx = ReceiverContext::new_for_test(&hs, itemize_client_config());

        let flags = ctx.dry_run_entry_iflags(
            &entry,
            &dir.path().join("fifo"),
            false,
            false,
            None,
            metadata::ModifyWindow::default(),
        );
        assert_eq!(
            flags,
            ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_REPORT_CHANGE | ItemFlags::ITEM_IS_NEW,
            "{flags:#06x}"
        );
    }

    /// The deferred flush must interleave directory and file itemize rows in
    /// flist-index order (a dir row immediately precedes its children), not
    /// batch every directory ahead of every file.
    ///
    /// Upstream itemizes in a single flist-index-order walk: `generate_files`
    /// (generator.c:3340-3355) calls `recv_generator` per `cur_flist->sorted[i]`
    /// in index order, and `recv_generator` (generator.c:2320-2323) itemizes
    /// each directory at its own flist position. For the flist
    /// `a/ a/f1 b/ b/f2` upstream prints `.d a/`, `>f a/f1`, `.d b/`, `>f b/f2`.
    /// oc's two-phase receiver recorded every `.d` row in the directory-creation
    /// pass before any `>f` row from the candidate pass, so a raw emission would
    /// yield `.d a/`, `.d b/`, `>f a/f1`, `>f b/f2`. Keying each row by its flist
    /// index and draining the BTreeMap in key order restores the interleave.
    ///
    /// This test drives the real `run_pipelined` record sites
    /// (`create_directories` + `build_files_to_transfer`) with deferral on and
    /// asserts the buffered rows land in index order. It fails if the batch
    /// emission returns: reverting to an immediate emit leaves the buffer empty
    /// (0 rows), and recording without the per-index key would order the two
    /// directory rows ahead of the two file rows.
    #[test]
    fn deferred_itemize_rows_interleave_in_flist_index_order() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, itemize_client_config());
        ctx.defer_itemize = true;
        ctx.file_list = vec![
            FileEntry::new_directory("a".into(), 0o755),  // idx 0
            FileEntry::new_file("a/f1".into(), 5, 0o644), // idx 1
            FileEntry::new_directory("b".into(), 0o755),  // idx 2
            FileEntry::new_file("b/f2".into(), 5, 0o644), // idx 3
        ]
        .into();

        let opts = metadata::MetadataOptions::default();
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());

        // Directory-creation pass records the `.d` rows (flist indices 0 and 2).
        ctx.create_directories(
            dest,
            &opts,
            None,
            None,
            &mut crate::receiver::directory::FailedDirectories::new(),
            &mut writer,
            #[cfg(unix)]
            None,
        )
        .expect("create_directories succeeds");

        // Candidate pass records the new-file transfer rows (indices 1 and 3).
        let mut metadata_errors = Vec::new();
        let mut stats = TransferStats::default();
        let _ = ctx.build_files_to_transfer(
            &mut writer,
            dest,
            #[cfg(unix)]
            None,
            &opts,
            None,
            &mut metadata_errors,
            &mut stats,
            None,
            None,
        );

        let rows: Vec<(usize, String)> = ctx
            .itemize_rows
            .borrow()
            .iter()
            .map(|(idx, lines)| (*idx, lines[0].clone()))
            .collect();

        let keys: Vec<usize> = rows.iter().map(|(idx, _)| *idx).collect();
        assert_eq!(
            keys,
            vec![0, 1, 2, 3],
            "itemize rows must be keyed by flist index and drain in index order"
        );

        // Interleaved dir/file/dir/file, not batched dir/dir/file/file.
        assert!(
            rows[0].1.starts_with("cd") && rows[0].1.contains('a'),
            "row 0 must be the created directory a/: {:?}",
            rows[0].1
        );
        assert!(
            rows[1].1.starts_with(">f") && rows[1].1.contains("a/f1"),
            "row 1 must be the new file a/f1 (before b/), not the b/ directory: {:?}",
            rows[1].1
        );
        assert!(
            rows[2].1.starts_with("cd") && rows[2].1.contains('b'),
            "row 2 must be the created directory b/ AFTER a/f1: {:?}",
            rows[2].1
        );
        assert!(
            rows[3].1.starts_with(">f") && rows[3].1.contains("b/f2"),
            "row 3 must be the new file b/f2: {:?}",
            rows[3].1
        );
    }

    /// The wire plan as `(flist index, iflags)` pairs.
    type PlanFlags = Vec<(usize, u32)>;
    /// The recorded itemize rows as `(flist index, rendered line)` pairs.
    type Rows = Vec<(usize, String)>;

    /// Runs the dry-run candidate + reporting passes exactly as both receiver
    /// drivers do, and returns the wire plan alongside the recorded rows.
    fn dry_run_pass(ctx: &ReceiverContext, dest: &Path) -> (PlanFlags, Rows) {
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let mut stats = TransferStats::default();
        let mut metadata_errors = Vec::new();
        let candidates = ctx
            .build_files_to_transfer(
                &mut writer,
                dest,
                #[cfg(unix)]
                None,
                &metadata::MetadataOptions::default(),
                None,
                &mut metadata_errors,
                &mut stats,
                None,
                None,
            )
            .expect("candidate pass");
        let plan =
            ctx.plan_dry_run_in_range(&mut writer, 0..ctx.file_list.len(), dest, &candidates);
        let rows = ctx
            .itemize_rows
            .borrow()
            .iter()
            .map(|(idx, lines)| (*idx, lines[0].clone()))
            .collect();
        (plan, rows)
    }

    /// A `--dry-run` receive must itemize every changing file-list entry, count
    /// every entry it would create, and put the same NDX + iflags on the wire a
    /// real run would - all without touching the destination.
    ///
    /// Upstream gates only the mutations: `do_mkdir` is `if (dry_run) return 0;`
    /// (syscall.c:2590) and `set_file_attrs()` returns early (rsync.c:532),
    /// while `itemize()` (generator.c:2305-2308) and `stats.created_files++`
    /// (receiver.c:999-1012) run unconditionally. oc's receive paths early-return
    /// out of the directory-creation, symlink, and candidate passes under
    /// `skip_dest_writes()`, so this shared pass is the only producer of all
    /// three - and it is shared precisely so the two drivers cannot answer
    /// differently.
    ///
    /// The `iflags` assertion is the load-bearing one for a PUSH: those exact
    /// bits are what the peer sender renders. Sending a bare `ITEM_TRANSFER`
    /// (what shipped) turned `>f+++++++++` into `<f.........` and left the
    /// peer's created-file tally at zero.
    #[test]
    fn dry_run_plan_reports_rows_counts_and_wire_flags_without_writing() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let hs = handshake();
        let mut config = itemize_client_config();
        config.flags.dry_run = true;
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.defer_itemize = true;
        ctx.file_list = vec![
            FileEntry::new_directory("d".into(), 0o755),  // idx 0
            FileEntry::new_file("d/f1".into(), 5, 0o644), // idx 1
            FileEntry::new_symlink("d/lnk".into(), 0o777, "target".into()), // idx 2
        ]
        .into();

        // Read-only pass against an empty destination: every entry is new.
        let (plan, rows) = dry_run_pass(&ctx, dest);

        let keys: Vec<usize> = rows.iter().map(|(idx, _)| *idx).collect();
        assert_eq!(
            keys,
            vec![0, 1, 2],
            "one itemize row per entry, in flist-index order"
        );
        assert!(
            rows[0].1.starts_with("cd") && rows[0].1.contains('d'),
            "new directory row: {:?}",
            rows[0].1
        );
        assert!(
            rows[1].1.starts_with(">f") && rows[1].1.contains("d/f1"),
            "new regular-file row: {:?}",
            rows[1].1
        );
        assert!(
            rows[2].1.starts_with("cL") && rows[2].1.contains("d/lnk"),
            "new symlink row: {:?}",
            rows[2].1
        );

        assert_eq!(
            plan,
            vec![
                (0, ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_IS_NEW),
                (1, ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_IS_NEW),
                // upstream: generator.c:2451-2452 - the symlink create path
                // passes ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE to itemize(), so
                // the wire bits carry REPORT_CHANGE even when ITEM_IS_NEW makes
                // the rendered row all `+`.
                (
                    2,
                    ItemFlags::ITEM_LOCAL_CHANGE
                        | ItemFlags::ITEM_REPORT_CHANGE
                        | ItemFlags::ITEM_IS_NEW,
                ),
            ],
            "the wire plan must carry the directory and symlink too, each with \
             the itemize flags a real run would have sent"
        );

        // upstream: receiver.c:999-1012 - created_files counts every ITEM_IS_NEW
        // entry; reg is the derived remainder (3 - 1 dir - 1 link = 1).
        let created = ctx.created_stats.get();
        assert_eq!(created.files, 3, "created_files");
        assert_eq!(created.dirs, 1, "created_dirs");
        assert_eq!(created.symlinks, 1, "created_symlinks");

        // The pass writes nothing: the destination stays empty.
        let entries: Vec<_> = std::fs::read_dir(dest)
            .expect("dest readable")
            .collect::<Result<Vec<_>, _>>()
            .expect("dest entries");
        assert!(
            entries.is_empty(),
            "dry-run itemize must not create any destination entry"
        );
    }

    /// Without `-i` the pass records no row - the bare `-v` name path handles
    /// verbose output instead - but it must still count what it would create
    /// and still plan the wire request.
    ///
    /// Upstream's `stats.created_files++` sits outside the itemize gate
    /// (receiver.c:1015 runs for every `ITEM_IS_NEW`, whether or not
    /// `stdout_format_has_i`), so `-n --stats` without `-i` reports the same
    /// "Number of created files" as `-ni --stats`. Folding the tally into the
    /// `-i` gate is the easy mistake this pins.
    #[test]
    fn dry_run_plan_counts_creations_without_the_itemize_flag() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let hs = handshake();
        let mut config = itemize_client_config();
        config.flags.info_flags.itemize = false;
        config.flags.dry_run = true;
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.defer_itemize = true;
        ctx.file_list = vec![FileEntry::new_file("f".into(), 1, 0o644)].into();

        let (plan, rows) = dry_run_pass(&ctx, dest);

        assert!(rows.is_empty(), "no itemize rows recorded without -i");
        assert_eq!(plan.len(), 1, "the file is still requested over the wire");
        assert_eq!(
            ctx.created_stats.get().files,
            1,
            "the created-file tally is independent of the -i gate"
        );
    }

    /// A server-mode receiver (the remote end of a PUSH) records no local row -
    /// upstream's `log.c:1149` gates the `FCLIENT` write on `!am_server` and the
    /// client's sender prints instead - but it must still classify every entry,
    /// because those classifications ARE the push's output once they cross the
    /// wire as iflags.
    #[test]
    fn dry_run_plan_on_a_server_receiver_still_classifies_for_the_wire() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let hs = handshake();
        let mut config = itemize_client_config();
        config.flags.dry_run = true;
        config.connection.client_mode = false;
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.defer_itemize = true;
        ctx.file_list = vec![
            FileEntry::new_directory("d".into(), 0o755),
            FileEntry::new_file("d/f1".into(), 5, 0o644),
        ]
        .into();

        let (plan, rows) = dry_run_pass(&ctx, dest);

        assert!(rows.is_empty(), "a server receiver prints no row itself");
        assert_eq!(
            plan,
            vec![
                (0, ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_IS_NEW),
                (1, ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_IS_NEW),
            ],
            "the client sender renders `cd+++++++++` / `<f+++++++++` from exactly \
             these bits, so they must survive the server-mode row suppression"
        );
    }

    /// Dry-run leg: a destination symlink pointing elsewhere must
    /// classify as a CHANGE (`ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE`, statret
    /// kept at 0 - generator.c:2446-2452), never ITEM_IS_NEW, and must not
    /// bump the created tally (receiver.c:999-1012 counts only ITEM_IS_NEW).
    #[test]
    #[cfg(unix)]
    fn dry_run_plan_classifies_repointed_symlink_as_change() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        std::os::unix::fs::symlink("oldtgt", dest.join("lnk")).expect("seed dest symlink");

        let hs = handshake();
        let mut config = itemize_client_config();
        config.flags.dry_run = true;
        config.flags.links = true;
        // With `-t` and a same-whole-second mtime the `t` column stays dark,
        // leaving exactly the base change bits on the wire.
        config.flags.times = true;
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.defer_itemize = true;
        let mut entry = FileEntry::new_symlink("lnk".into(), 0o777, "newtgt".into());
        {
            use std::os::unix::fs::MetadataExt;
            let old_meta = std::fs::symlink_metadata(dest.join("lnk")).expect("lstat");
            entry.set_mtime(old_meta.mtime(), 0);
        }
        ctx.file_list = vec![entry].into();

        let (plan, rows) = dry_run_pass(&ctx, dest);

        assert_eq!(
            plan,
            vec![(
                0,
                ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_REPORT_CHANGE
            )],
            "a re-pointed symlink keeps statret == 0: change bits, no ITEM_IS_NEW"
        );
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].1.starts_with("cLc"),
            "dry-run row is a change row, not `cL+++++++++`: {:?}",
            rows[0].1
        );
        assert_eq!(
            ctx.created_stats.get().symlinks,
            0,
            "a replaced symlink is not a creation"
        );
    }

    /// Dry-run leg: a regular file over a symlink, whether or not the symlink
    /// resolves, or over any other entry that is not a regular file, is a
    /// creation. The real run removes the entry before it itemizes
    /// (generator.c:2595-2612), so comparing the file with the entry's own size
    /// and time would announce a change the real run never prints.
    #[test]
    #[cfg(unix)]
    fn dry_run_plan_counts_a_file_over_a_non_regular_entry_as_new() {
        use crate::generator::ItemFlags;

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        std::fs::write(dest.join("target"), b"twelve bytes").expect("seed link target");
        std::os::unix::fs::symlink("nowhere", dest.join("dangling")).expect("dangling symlink");
        std::fs::create_dir(dest.join("emptydir")).expect("seed directory");
        std::os::unix::fs::symlink("target", dest.join("link")).expect("symlink to a file");
        std::fs::write(dest.join("regular"), b"twelve bytes").expect("seed regular file");

        let hs = handshake();
        let mut config = itemize_client_config();
        config.flags.dry_run = true;
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.defer_itemize = true;
        ctx.file_list = Vec::from(
            ["dangling", "emptydir", "link", "regular"]
                .map(|name| FileEntry::new_file(name.into(), 5, 0o644)),
        )
        .into();

        let (plan, rows) = dry_run_pass(&ctx, dest);

        let new = ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_IS_NEW;
        assert_eq!(plan.len(), 4, "every file is requested: {plan:?}");
        for (idx, iflags) in &plan[..3] {
            assert_eq!(*iflags, new, "entry {idx} replaces a non-regular entry");
            assert!(
                rows[*idx].1.starts_with(">f+++++++++"),
                "entry {idx}: {:?}",
                rows[*idx].1
            );
        }
        assert_eq!(
            plan[3].1 & ItemFlags::ITEM_IS_NEW,
            0,
            "a regular file in place is compared, not created"
        );
        assert_eq!(ctx.created_stats.get().files, 3);
        assert!(
            std::fs::symlink_metadata(dest.join("dangling")).is_ok_and(|m| m.is_symlink()),
            "a dry run keeps the entry"
        );
    }
}

/// Receiver SKIP-notice fidelity: the generator emits `rprintf(FINFO, ...)`
/// chatter for files it declines to transfer. These tests pin the exact
/// upstream text and the `INFO_GTE(SKIP, N)` gate for each notice, and assert
/// silence below the gate.
#[cfg(test)]
mod skip_notice_tests {
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;

    use logging::{InfoFlag, VerbosityConfig};
    use metadata::MetadataOptions;
    use protocol::ProtocolVersion;
    use protocol::flist::FileEntry;

    use crate::config::ServerConfig;
    use crate::flags::ParsedServerFlags;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::receiver::stats::TransferStats;
    use crate::role::ServerRole;

    /// Records every `MSG_INFO` frame emitted by a server-mode receiver so the
    /// tests can assert the exact skip-notice bytes.
    #[derive(Default)]
    struct CaptureWriter {
        lines: Vec<String>,
    }

    impl io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl crate::writer::MsgInfoSender for CaptureWriter {
        fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
            self.lines.push(String::from_utf8_lossy(data).into_owned());
            Ok(())
        }
    }

    fn handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// A server-mode receiver: skip notices route through `send_msg_info` (the
    /// `MSG_INFO` sink) instead of the client's stdout, so `CaptureWriter` sees
    /// them verbatim.
    fn server_config() -> ServerConfig {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-r".to_owned(),
            flags: ParsedServerFlags {
                recursive: true,
                ..ParsedServerFlags::default()
            },
            args: vec![OsString::from(".")],
            ..Default::default()
        };
        config.connection.client_mode = false;
        config
    }

    /// Runs the candidate pass at a given `--info=skip` level and returns the
    /// captured notice lines.
    fn run(
        config: ServerConfig,
        skip_level: u8,
        files: Vec<FileEntry>,
        dest: &Path,
    ) -> Vec<String> {
        let mut cfg = VerbosityConfig::default();
        cfg.info.set(InfoFlag::Skip, skip_level);
        logging::init(cfg);

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = files.into();

        let mut writer = CaptureWriter::default();
        let opts = MetadataOptions::default();
        let mut errs = Vec::new();
        let mut stats = TransferStats::default();
        let _ = ctx.build_files_to_transfer(
            &mut writer,
            dest,
            #[cfg(unix)]
            None,
            &opts,
            None,
            &mut errs,
            &mut stats,
            None,
            None,
        );
        writer.lines
    }

    /// upstream: generator.c:2562-2576. A file over `--max-size` or under
    /// `--min-size` is skipped with `"%s is over max-size"` / `"%s is under
    /// min-size"`, gated on `INFO_GTE(SKIP, 1)`. Below the gate the skip is
    /// silent. The order (over-max before under-min) mirrors upstream.
    #[test]
    fn size_bound_notices_match_upstream_text_and_gate() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let files = || {
            vec![
                FileEntry::new_file("big".into(), 200, 0o644),
                FileEntry::new_file("small".into(), 5, 0o644),
                FileEntry::new_file("ok".into(), 50, 0o644),
            ]
        };
        let cfg = || {
            let mut c = server_config();
            c.file_selection.max_file_size = Some(100);
            c.file_selection.min_file_size = Some(10);
            c
        };

        // SKIP1: both out-of-bounds files are named; the in-bounds file is not.
        let lines = run(cfg(), 1, files(), dest);
        assert_eq!(
            lines,
            vec![
                "big is over max-size\n".to_owned(),
                "small is under min-size\n".to_owned(),
            ]
        );

        // Below the gate the skip is silent (business rule: no chatter without
        // -vv / --info=skip).
        assert!(run(cfg(), 0, files(), dest).is_empty());
    }

    /// upstream: generator.c:2553-2577 recv_generator() - the max/min-size
    /// tests run only after the `ftype != FT_REG` branch has returned, so they
    /// gate regular files alone. A directory, symlink or FIFO whose length is
    /// outside the window is still created and never draws a size notice; a
    /// regular file outside it is skipped.
    #[test]
    fn size_bounds_gate_only_regular_files() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let files = || {
            let mut long_link =
                FileEntry::new_symlink("long_link".into(), 0o777, "t".repeat(200).into());
            long_link.set_size(200);
            vec![
                FileEntry::new_directory("dir".into(), 0o755),
                FileEntry::new_fifo("fifo".into(), 0o644),
                long_link,
                FileEntry::new_symlink("short_link".into(), 0o777, "t".into()),
                FileEntry::new_file("big".into(), 200, 0o644),
                FileEntry::new_file("small".into(), 5, 0o644),
            ]
        };
        let mut config = server_config();
        config.file_selection.max_file_size = Some(100);
        config.file_selection.min_file_size = Some(10);

        assert_eq!(
            run(config, 1, files(), dest),
            vec![
                "big is over max-size\n".to_owned(),
                "small is under min-size\n".to_owned(),
            ]
        );
    }

    /// upstream: generator.c:2165-2197. With `--existing`, a regular file
    /// absent at the destination is never created; upstream prints `not
    /// creating new file "%s"` (literal quotes) at `INFO_GTE(SKIP, 1)`, silent
    /// otherwise.
    #[test]
    fn not_creating_new_file_notice_match_upstream_text_and_gate() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let files = || vec![FileEntry::new_file("newfile".into(), 10, 0o644)];
        let cfg = || {
            let mut c = server_config();
            c.file_selection.existing_only = true;
            c
        };

        let lines = run(cfg(), 1, files(), dest);
        assert_eq!(
            lines,
            vec!["not creating new file \"newfile\"\n".to_owned()]
        );

        assert!(run(cfg(), 0, files(), dest).is_empty());
    }

    /// upstream: generator.c:1965-2939. `recv_generator` tests every
    /// per-file skip in one strictly sequential pass, so the max/min-size skip
    /// (2118-2133) is evaluated right after the `--existing` not-creating check
    /// (1757) for the *same* file. The notices therefore interleave in flist
    /// order; a size notice must never batch ahead of a not-creating notice for
    /// an earlier file. This matters because drop-in tools parse rsync's output
    /// stream line-by-line in order: a reordered notice block changes the
    /// observable transcript even though every individual line is correct.
    #[test]
    fn skip_notices_interleave_in_flist_order() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        // `b_big` / `d_small` must exist at the destination so `--existing`
        // routes them to the size check (Some branch) rather than emitting a
        // not-creating notice; `a_new` / `e_new` stay absent.
        std::fs::write(dest.join("b_big"), b"x").expect("seed dest b_big");
        std::fs::write(dest.join("d_small"), b"x").expect("seed dest d_small");
        let files = || {
            vec![
                FileEntry::new_file("a_new".into(), 50, 0o644),
                FileEntry::new_file("b_big".into(), 200, 0o644),
                FileEntry::new_file("d_small".into(), 5, 0o644),
                FileEntry::new_file("e_new".into(), 50, 0o644),
            ]
        };
        let cfg = || {
            let mut c = server_config();
            c.file_selection.existing_only = true;
            c.file_selection.max_file_size = Some(100);
            c.file_selection.min_file_size = Some(10);
            c
        };

        let lines = run(cfg(), 1, files(), dest);
        assert_eq!(
            lines,
            vec![
                "not creating new file \"a_new\"\n".to_owned(),
                "b_big is over max-size\n".to_owned(),
                "d_small is under min-size\n".to_owned(),
                "not creating new file \"e_new\"\n".to_owned(),
            ]
        );
    }

    /// upstream: generator.c:2198-2219. With `--ignore-existing`, a file
    /// already present is skipped with `"%s exists%s"`. At SKIP1 the suffix is
    /// empty; at SKIP2 it names the reason. The suffix must NOT leak at SKIP1
    /// (else oc would out-chatter upstream).
    #[test]
    fn ignore_existing_notice_suffix_matches_upstream_per_level() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        std::fs::write(dest.join("exists.txt"), b"12345").expect("seed dest file (5 bytes)");

        // Source length differs from the 5-byte destination.
        let files = || vec![FileEntry::new_file("exists.txt".into(), 10, 0o644)];
        let base_cfg = || {
            let mut c = server_config();
            c.file_selection.ignore_existing = true;
            c
        };

        // SKIP1: no suffix.
        let lines = run(base_cfg(), 1, files(), dest);
        assert_eq!(lines, vec!["exists.txt exists\n".to_owned()]);

        // SKIP2, no --checksum: size mismatch -> " (file change)".
        let lines = run(base_cfg(), 2, files(), dest);
        assert_eq!(lines, vec!["exists.txt exists (file change)\n".to_owned()]);

        // SKIP2, --checksum: the same size mismatch reports " (sum change)".
        let sum_cfg = || {
            let mut c = base_cfg();
            c.flags.checksum = true;
            c
        };
        let lines = run(sum_cfg(), 2, files(), dest);
        assert_eq!(lines, vec!["exists.txt exists (sum change)\n".to_owned()]);

        // Below the gate: the skip is entirely silent.
        assert!(run(base_cfg(), 0, files(), dest).is_empty());
    }

    /// Type-change branch - upstream: generator.c:2203-2204. When the
    /// destination is a directory but the source is a regular file, the SKIP2
    /// suffix is " (type change)".
    #[test]
    fn ignore_existing_type_change_suffix() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        std::fs::create_dir(dest.join("typed")).expect("seed dest directory");

        let files = || vec![FileEntry::new_file("typed".into(), 10, 0o644)];
        let cfg = || {
            let mut c = server_config();
            c.file_selection.ignore_existing = true;
            c
        };

        let lines = run(cfg(), 2, files(), dest);
        assert_eq!(lines, vec!["typed exists (type change)\n".to_owned()]);
    }
}

/// Quick-check "is uptodate" reporting: upstream's generator reports every
/// quick-check match at `INFO_GTE(NAME, 2)` through `set_file_attrs()`'s
/// `ATTRS_REPORT` (rsync.c:868-873), and a server-side generator frames the
/// line as `MSG_INFO` so the far-end client renders it and counts its bytes
/// in `received` (log.c:626-642). These tests pin the exact text, the NAME
/// gate, and the itemize suppression (generator.c:3259).
#[cfg(test)]
mod uptodate_notice_tests {
    use std::io;
    use std::path::Path;

    use logging::{InfoFlag, VerbosityConfig};
    use metadata::MetadataOptions;
    use protocol::ProtocolVersion;
    use protocol::flist::FileEntry;

    use crate::config::ServerConfig;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::receiver::stats::TransferStats;
    use crate::role::ServerRole;

    /// Records every `MSG_INFO` and `MSG_ERROR_XFER` frame a server-mode
    /// receiver emits.
    #[derive(Default)]
    struct CaptureWriter {
        lines: Vec<String>,
        errors: Vec<String>,
    }

    impl io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl crate::writer::MsgInfoSender for CaptureWriter {
        fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
            self.lines.push(String::from_utf8_lossy(data).into_owned());
            Ok(())
        }
        fn send_msg_error_xfer(&mut self, data: &[u8]) -> io::Result<()> {
            self.errors.push(String::from_utf8_lossy(data).into_owned());
            Ok(())
        }
    }

    fn handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    fn server_config() -> ServerConfig {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            ..Default::default()
        };
        config.connection.client_mode = false;
        config
    }

    /// Whole-second mtime pinned on both the seeded destination file and the
    /// flist entry, so the quick-check matches on every filesystem regardless
    /// of sub-second timestamp granularity.
    const SEED_MTIME: i64 = 1_700_000_000;

    /// Seeds `dest/<name>` with `size` bytes and returns a matching flist
    /// entry whose size and mtime satisfy the quick-check.
    fn uptodate_entry(dest: &Path, name: &str, size: usize) -> FileEntry {
        let path = dest.join(name);
        std::fs::write(&path, vec![b'x'; size]).expect("seed dest file");
        let stamp = filetime::FileTime::from_unix_time(SEED_MTIME, 0);
        test_support::file_times::set_file_mtime(&path, stamp).expect("pin dest mtime");
        let mut entry = FileEntry::new_file(name.into(), size as u64, 0o644);
        entry.set_mtime(SEED_MTIME, 0);
        entry
    }

    /// Runs the candidate pass at a given `--info=name` level and returns the
    /// captured `MSG_INFO` lines.
    fn run(
        config: ServerConfig,
        name_level: u8,
        files: Vec<FileEntry>,
        dest: &Path,
    ) -> Vec<String> {
        let mut cfg = VerbosityConfig::default();
        cfg.info.set(InfoFlag::Name, name_level);
        logging::init(cfg);

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = files.into();

        let mut writer = CaptureWriter::default();
        let opts = MetadataOptions::default();
        let mut errs = Vec::new();
        let mut stats = TransferStats::default();
        let _ = ctx.build_files_to_transfer(
            &mut writer,
            dest,
            #[cfg(unix)]
            None,
            &opts,
            None,
            &mut errs,
            &mut stats,
            None,
            None,
        );
        writer.lines
    }

    /// upstream: syscall.c:4416-4433 `held_dfd_for()` - the generator stats a
    /// regular-file destination through the held parent beneath the pinned
    /// root, and its `link_stat()` fallback walks the same way, so a parent
    /// directory swapped for a symlink to a tree outside the destination is
    /// never followed. The refused stat is reported and the file skipped
    /// (generator.c:2689-2703): a quick-check match out there neither makes
    /// the file look up to date nor lets it be written through the symlink.
    /// Measured on 3.5.1: `recv_generator: failed to stat "dest/sub/f": Too
    /// many levels of symbolic links (40)`, exit 23.
    #[cfg(unix)]
    #[test]
    fn sandboxed_stat_through_a_symlinked_parent_is_reported_and_skipped() {
        let dir = test_support::create_tempdir();
        let dest = dir.path().join("dest");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&dest).expect("create dest");
        std::fs::create_dir_all(&outside).expect("create outside");
        let bait = uptodate_entry(&outside, "f", 30);
        std::os::unix::fs::symlink(&outside, dest.join("sub")).expect("plant parent symlink");
        let mut entry = FileEntry::new_file("sub/f".into(), 30, 0o644);
        entry.set_mtime(SEED_MTIME, 0);
        assert_eq!(bait.size(), entry.size());

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, server_config());
        ctx.file_list = vec![entry].into();
        let sandbox = fast_io::DirSandbox::open_root(&dest).expect("open sandbox");
        let mut errs = Vec::new();
        let mut stats = TransferStats::default();
        let mut writer = CaptureWriter::default();
        let requested = ctx
            .build_files_to_transfer(
                &mut writer,
                &dest,
                Some(&sandbox),
                &MetadataOptions::default(),
                None,
                &mut errs,
                &mut stats,
                None,
                None,
            )
            .expect("candidate pass");
        assert!(
            requested.is_empty(),
            "a refused stat is not a missing file: {requested:?}"
        );
        assert!(
            writer.lines.iter().all(|l| !l.contains("is uptodate")),
            "the outside match must not satisfy the quick-check: {:?}",
            writer.lines
        );
        assert_eq!(writer.errors.len(), 1, "{:?}", writer.errors);
        assert!(
            writer.errors[0].starts_with("rsync: [generator] recv_generator: failed to stat \""),
            "{:?}",
            writer.errors
        );
    }
    /// upstream: rsync.c:872 - at NAME2 every quick-check match is reported as
    /// `"%s is uptodate"`, framed as `MSG_INFO` by a server generator so the
    /// client both prints it and counts its bytes. A stale file (mtime
    /// mismatch) transfers instead and must NOT be reported uptodate.
    #[test]
    fn uptodate_notice_at_name2_frames_msg_info() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let fresh = uptodate_entry(dest, "same", 30);
        let mut stale = uptodate_entry(dest, "stale", 30);
        stale.set_mtime(1, 0);

        let lines = run(server_config(), 2, vec![fresh, stale], dest);
        assert_eq!(lines, vec!["same is uptodate\n".to_owned()]);
    }

    /// upstream: rsync.c:869-872 - the two arms are distinct: a quick-check
    /// match whose attributes were retouched reports the bare name (`updated`),
    /// while an untouched one reports `"is uptodate"`. Reporting "uptodate" for
    /// a file whose permissions just changed would tell the operator nothing
    /// happened when something did.
    #[cfg(unix)]
    #[test]
    fn retouched_attrs_report_bare_name_not_uptodate() {
        use std::os::unix::fs::PermissionsExt;

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let entry = uptodate_entry(dest, "perms", 30);
        // Source mode is 0o644 (uptodate_entry); make the destination differ so
        // the metadata apply fires while size and mtime still quick-check.
        std::fs::set_permissions(dest.join("perms"), std::fs::Permissions::from_mode(0o600))
            .expect("skew dest permissions");

        let lines = run(server_config(), 2, vec![entry], dest);
        assert_eq!(lines, vec!["perms\n".to_owned()]);
    }

    /// upstream: rsync.c:868 - the report is gated on `INFO_GTE(NAME, 2)`;
    /// at `-v` (NAME1) and below, quiet transfers must stay byte-identical.
    #[test]
    fn uptodate_notice_silent_below_name2() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let entry = || vec![uptodate_entry(dest, "same", 30)];

        assert!(run(server_config(), 1, entry(), dest).is_empty());
        assert!(run(server_config(), 0, entry(), dest).is_empty());
    }

    /// A client-side generator (pull) must route the line through the stamped
    /// diagnostic buffer, NOT frame it and NOT write it straight to stdout.
    /// Framing would send generator chatter to the server; writing directly to
    /// stdout would jump ahead of the buffered `delta-transmission` notice and
    /// invert upstream's order (generator.c:3301 before rsync.c:872).
    #[test]
    fn client_mode_routes_uptodate_through_event_buffer() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let files = vec![uptodate_entry(dest, "same", 30)];

        let mut config = server_config();
        config.connection.client_mode = true;
        let framed = run(config, 2, files, dest);
        assert!(
            framed.is_empty(),
            "a pulling client must not frame the notice: {framed:?}"
        );

        let buffered: Vec<String> = logging::drain_events()
            .into_iter()
            .filter_map(|event| match event {
                logging::DiagnosticEvent::Info { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert!(
            buffered.iter().any(|m| m == "same is uptodate"),
            "client-side notice must reach the stamped buffer: {buffered:?}"
        );
    }

    /// upstream: generator.c:3259 - `maybe_ATTRS_REPORT` is zeroed while
    /// itemize output is active (`stdout_format_has_i`), so `-i -vv` must not
    /// add uptodate lines on top of the itemize rows.
    #[test]
    fn uptodate_notice_suppressed_by_itemize() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let files = vec![uptodate_entry(dest, "same", 30)];

        let mut config = server_config();
        config.flags.info_flags.itemize = true;
        let lines = run(config, 2, files, dest);
        assert!(
            !lines.iter().any(|l| l.contains("is uptodate")),
            "itemize mode must suppress ATTRS_REPORT: {lines:?}"
        );
    }
}

/// A real hardlink follower decoded by a receiver running without -H.
///
/// upstream: flist.c:1121-1122 reads the follower group-index varint under
/// `protocol_version >= 30 && BITS_SETnUNSET(xflags, XMIT_HLINKED,
/// XMIT_HLINK_FIRST)` with no `preserve_hard_links` check, so the no--H
/// receiver consumes the same bytes a -H sender wrote or the flist stream
/// desyncs. `recv_file_entry()` then records `FLAG_HLINKED` only under
/// `preserve_hard_links` (flist.c:1423-1432) and generator.c:2383 re-checks
/// the option, so without -H the follower has no hardlink effect and must
/// transfer normally. Pre-fix the decoded bit survived without -H,
/// `is_hardlink_follower` (quick_check.rs) matched, and the receiver silently
/// dropped the file from the transfer set at exit 0 while `plan_dry_run_in_range` still
/// itemized it as created - so `--dry-run` and the real run disagreed about
/// the same wire stream.
#[cfg(test)]
mod hlink_wire_flag_tests {
    use std::ffi::OsString;

    use metadata::MetadataOptions;
    use protocol::ProtocolVersion;
    use protocol::flist::FileEntry;

    use crate::config::ServerConfig;
    use crate::flags::ParsedServerFlags;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::receiver::stats::TransferStats;
    use crate::role::ServerRole;

    /// Decodes a genuine hardlink follower through the real wire decode path
    /// with the same no--H reader the receiver constructs (receiver/context.rs
    /// `with_preserve_hard_links(config.flags.hard_links)`).
    ///
    /// A -H sender emits a leader (`XMIT_HLINK_FIRST`, full metadata) followed
    /// by an abbreviated follower (`XMIT_HLINKED` + a group-index varint, no
    /// metadata). upstream: flist.c:1121-1122 reads that varint on the flag bits
    /// alone, so the no--H receiver consumes the same bytes or the stream
    /// desyncs; recv_file_entry() then clears the surviving `FLAG_HLINKED`
    /// interpretation when -H is off (read/mod.rs) so the follower stays a
    /// plain file rather than a dropped "follower".
    fn decode_follower_without_h() -> FileEntry {
        use protocol::flist::{FileListReader, FileListWriter};

        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let mut data = Vec::new();
        let mut writer = FileListWriter::new(protocol).with_preserve_hard_links(true);

        // upstream: hlink.c:match_hard_links() - u32::MAX marks the group
        // leader (XMIT_HLINK_FIRST); a later member points back at its NDX.
        let mut leader = FileEntry::new_file("leader.txt".into(), 7, 0o100644);
        leader.set_mtime(1_600_000_000, 0);
        leader.set_hardlink_idx(u32::MAX);
        let mut follower = FileEntry::new_file("victim.txt".into(), 7, 0o100644);
        follower.set_mtime(1_600_000_000, 0);
        follower.set_hardlink_idx(0);

        writer.write_entry(&mut data, &leader).unwrap();
        writer.write_entry(&mut data, &follower).unwrap();
        writer.write_end(&mut data, None).unwrap();

        // Decode with the receiver's no--H reader, threading the growing
        // segment so the abbreviated follower resolves its leader
        // (flist.c:1134-1171 `goto create_object`).
        let mut reader = FileListReader::new(protocol);
        let mut cursor = std::io::Cursor::new(&data[..]);
        let mut decoded: Vec<FileEntry> = Vec::new();
        while let Some(entry) = reader
            .read_entry_with_flist(&mut cursor, &decoded.clone())
            .unwrap()
        {
            decoded.push(entry);
        }
        assert_eq!(
            cursor.position() as usize,
            data.len(),
            "the follower varint is consumed on the flag bits alone; the stream stays in sync"
        );
        assert_eq!(decoded.len(), 2, "leader + follower decode");

        let follower = decoded.pop().unwrap();
        assert_eq!(follower.name(), "victim.txt");
        // Without -H the decoded FLAG_HLINKED interpretation is cleared, so the
        // follower is a plain file the transfer set keeps rather than drops.
        assert!(
            !follower.hlinked(),
            "no--H decode must clear FLAG_HLINKED so the follower is not silently dropped"
        );
        follower
    }

    #[test]
    fn stray_hlinked_flag_without_h_transfers_and_dry_run_agrees() {
        let hostile = decode_follower_without_h();

        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let handshake = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-r".to_owned(),
            flags: ParsedServerFlags {
                recursive: true,
                ..ParsedServerFlags::default()
            },
            args: vec![OsString::from(".")],
            ..Default::default()
        };
        let mut ctx = ReceiverContext::new_for_test(&handshake, config);
        ctx.file_list = vec![hostile].into();

        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let mut metadata_errors = Vec::new();
        let mut stats = TransferStats::default();
        let files = ctx
            .build_files_to_transfer(
                &mut writer,
                dest,
                #[cfg(unix)]
                None,
                &MetadataOptions::default(),
                None,
                &mut metadata_errors,
                &mut stats,
                None,
                None,
            )
            .expect("candidate pass");
        assert_eq!(
            files.len(),
            1,
            "without -H a hardlink-flagged entry must transfer normally; \
             dropping it is a silent omission at exit 0"
        );
        assert_eq!(
            ctx.file_list[files[0].0].path().to_string_lossy(),
            "victim.txt"
        );

        // --dry-run must agree with the real run about the same stream: the
        // one file the real run requests is the one the dry run plans and
        // counts as created.
        let created_before = ctx.created_stats.get().files;
        let plan = ctx.plan_dry_run_in_range(&mut writer, 0..ctx.file_list.len(), dest, &files);
        assert_eq!(plan.len(), 1, "dry-run plan must contain the same file");
        assert_eq!(
            plan[0].0, files[0].0,
            "dry-run and real run must agree on the entry"
        );
        assert_eq!(
            ctx.created_stats.get().files - created_before,
            files.len() as u64,
            "dry-run creation tally must match the requested transfer count"
        );
    }
}

#[cfg(test)]
mod append_gate_tests {
    use std::ffi::OsString;
    use std::path::Path;

    use metadata::MetadataOptions;
    use protocol::ProtocolVersion;
    use protocol::flist::FileEntry;

    use crate::config::ServerConfig;
    use crate::flags::ParsedServerFlags;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::receiver::stats::TransferStats;
    use crate::role::ServerRole;

    /// Names the files the generator requests from the sender under `--append`.
    fn requested(dest: &Path, dry_run: bool) -> Vec<String> {
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let handshake = HandshakeResult {
            protocol,
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let config = ServerConfig {
            role: ServerRole::Receiver,
            protocol,
            flag_string: "-r".to_owned(),
            flags: ParsedServerFlags {
                recursive: true,
                append: true,
                dry_run,
                ..ParsedServerFlags::default()
            },
            args: vec![OsString::from(".")],
            ..Default::default()
        };
        let mut ctx = ReceiverContext::new_for_test(&handshake, config);
        let file = |name: &str, len: u64| {
            let mut entry = FileEntry::new_file(name.into(), len, 0o100644);
            entry.set_mtime(1_000_000_000, 0);
            entry
        };
        ctx.file_list = vec![file("equal", 4), file("longer", 2), file("shorter", 4)].into();

        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let mut metadata_errors = Vec::new();
        let mut stats = TransferStats::default();
        ctx.build_files_to_transfer(
            &mut writer,
            dest,
            #[cfg(unix)]
            None,
            &MetadataOptions::default(),
            None,
            &mut metadata_errors,
            &mut stats,
            None,
            None,
        )
        .expect("candidate pass")
        .iter()
        .map(|(idx, _, _)| ctx.file_list[*idx].name().to_owned())
        .collect()
    }

    /// Seeds destinations equal to, longer than and shorter than their
    /// sources. The source mtime differs from the destinations', so every file
    /// fails the quick check and reaches the append gate.
    fn seed_destinations(dest: &Path) {
        std::fs::write(dest.join("equal"), b"1234").unwrap();
        std::fs::write(dest.join("longer"), b"12345678").unwrap();
        std::fs::write(dest.join("shorter"), b"12").unwrap();
    }

    /// upstream: generator.c:2743 - `--append` only ever adds bytes past the
    /// destination's end, so a destination already as long as the source (or
    /// longer) has nothing to receive and is skipped. Requesting it instead
    /// rewrites the file from the sender's data and truncates a longer
    /// destination.
    #[test]
    fn append_requests_only_destinations_shorter_than_source() {
        let dir = test_support::create_tempdir();
        seed_destinations(dir.path());

        assert_eq!(requested(dir.path(), false), vec!["shorter".to_owned()]);
    }

    /// upstream: generator.c:3266 runs before the `do_xfers` split, so a dry
    /// run must plan exactly the files the real run would request.
    #[test]
    fn append_dry_run_plans_only_destinations_shorter_than_source() {
        let dir = test_support::create_tempdir();
        seed_destinations(dir.path());

        assert_eq!(requested(dir.path(), true), vec!["shorter".to_owned()]);
    }
}
