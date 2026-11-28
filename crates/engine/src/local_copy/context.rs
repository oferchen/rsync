//! Execution context and helper types for local filesystem copies.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use std::sync::Arc;

use super::WireTally;
use super::buffer_pool::{BufferPool, global_buffer_pool};
use super::deferred_sync::{DeferredSync, SyncStrategy};
use super::filter_program::{
    FilterContext, FilterOutcome, FilterProgram, FilterSegment, FilterSegmentLayers,
    FilterSegmentStack,
};

#[cfg(all(unix, feature = "xattr"))]
use super::store_effective_fake_super_if_requested;
#[cfg(all(unix, feature = "xattr"))]
use super::sync_nfsv4_acls_if_requested;
#[cfg(all(unix, feature = "xattr"))]
use super::sync_xattrs_if_requested;
#[cfg(all(any(unix, windows), feature = "acl"))]
use super::{apply_source_acls_if_requested, sync_acls_if_requested};

use super::{
    BackupCopyError, BackupCopyStep, BackupDirCache, CopyComparison, DeleteTiming,
    DestinationWriteGuard, HardLinkTracker, LiteralLatch, LocalCopyAction, LocalCopyArgumentError,
    LocalCopyError, LocalCopyErrorKind, LocalCopyExecution, LocalCopyFileKind, LocalCopyMetadata,
    LocalCopyOptions, LocalCopyProgress, LocalCopyRecord, LocalCopyRecordHandler, LocalCopyReport,
    LocalCopySummary, MergeFileOrigin, MergeFileRegistry, NestedDirMerge, ReferenceDirectory,
    SparseWriteState, compute_backup_path, copy_entry_to_backup, copy_pre_image_to_backup,
    create_backup_parents, delete_extraneous_entries, dir_merge_file_present,
    filter_program_local_error, load_dir_merge_rules_recursive, map_metadata_error,
    record_directory_subtree, remove_source_entry_if_requested, resolve_dir_merge_path,
    should_skip_copy, skip_matched_sparse, symlink_target_is_safe, trace_make_backup_copy,
    trace_make_backup_device, trace_make_backup_hlink, trace_make_backup_rename,
    trace_make_backup_symlink, write_sparse_chunk,
};
use super::{ScanRoot, SourceSpec};
use crate::block_touch::BlockTouchTracker;
use crate::delta::{DeltaSignatureIndex, UpstreamHashTable};
use crate::signature::SignatureBlock;
use ::metadata::{
    MetadataOptions, apply_file_metadata_with_options, apply_symlink_metadata_with_options,
};
use checksums::strong::Xxh3_128;
// Used only by the `#[cfg(unix)]` hardlink-candidate mtime compare in
// context_impl/state.rs; on other platforms the name would be unused.
#[cfg(unix)]
use ::metadata::ModifyWindow;
use bandwidth::{BandwidthLimitComponents, BandwidthLimiter};
use checksums::RollingChecksum;
use compress::algorithm::CompressionAlgorithm;
use filters::FilterRule;
use logging::{info_log, info_log_bytes};

/// Returns a path's raw bytes for embedding in a byte-capable notice.
///
/// On Unix the filename bytes are taken verbatim so a non-UTF-8 name survives
/// to the notice render boundary - where `escape_for_output` escapes it - instead
/// of being replaced with U+FFFD. This mirrors upstream, whose diagnostic buffer
/// holds the raw filename bytes. On other platforms a `Path` is UTF-8 by
/// construction, so `to_string_lossy` is exact.
fn path_display_bytes(path: &std::path::Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}
use protocol::flist::FileListWriter;

use super::overrides::{backup_rename, create_backup_hard_link};
#[cfg(target_os = "linux")]
use super::overrides::{cached_parent_device, same_filesystem};

/// Aggregated result of a local copy operation, containing the transfer
/// summary, optional per-file event records, and the destination root path.
pub(crate) struct CopyOutcome {
    summary: LocalCopySummary,
    events: Option<Vec<LocalCopyRecord>>,
    destination_root: PathBuf,
}

impl CopyOutcome {
    /// Consumes the outcome and returns only the transfer summary.
    pub(super) fn into_summary(self) -> LocalCopySummary {
        self.summary
    }

    /// Consumes the outcome and returns both the summary and a detailed report.
    pub(super) fn into_summary_and_report(self) -> (LocalCopySummary, LocalCopyReport) {
        let summary = self.summary;
        let records = self.events.unwrap_or_default();
        (
            summary,
            LocalCopyReport::new(summary, records, self.destination_root),
        )
    }
}

/// Mutable execution context threaded through every stage of a local copy.
///
/// Holds transfer options, progress tracking, filter state, deferred
/// operations, and the buffer pool. Created once per `local_copy()` call
/// and consumed to produce a [`CopyOutcome`].
/// A source entry's access ACL and, for a directory, its default ACL, as
/// `FileListWriter::set_pending_acl` takes them.
pub(crate) type BatchSourceAcl = (protocol::acl::RsyncAcl, Option<protocol::acl::RsyncAcl>);

/// One entry's ACL and xattrs, read once by the sender half of a local copy.
///
/// upstream: flist.c:2054-2091 send_file_name() reads both as it lists the
/// entry; the receiver half applies what the list carried and never reads
/// the source again.
#[derive(Default)]
pub(crate) struct SourceAttrs {
    /// The sender's xattr list, in wire form.
    #[cfg(all(any(unix, windows), feature = "xattr"))]
    pub(crate) xattrs: Option<protocol::xattr::XattrList>,
    /// The access ACL and, for a directory, the default ACL.
    #[cfg(all(target_os = "linux", feature = "acl"))]
    pub(crate) acls: Option<::metadata::LocalAcls>,
}

pub(crate) struct CopyContext<'a> {
    mode: LocalCopyExecution,
    options: LocalCopyOptions,
    hard_links: HardLinkTracker,
    limiter: Option<BandwidthLimiter>,
    summary: LocalCopySummary,
    events: Option<Vec<LocalCopyRecord>>,
    filter_program: Option<FilterProgram>,
    /// The receiver half's rules, which protect and delete; `filter_program`
    /// is the sender's, which hides.
    receiver_filter_program: Option<FilterProgram>,
    /// Source-side per-directory merge filter stacks, maintained by the
    /// recursive transfer walk (`enter_directory`) and read by the transfer
    /// filter decision (`allows`). Each stack frame matches one
    /// `enter_directory_for_path` call; the frame's `active_rules` is the
    /// cumulative set inherited from the parent frame plus any rules newly
    /// registered while processing the current directory's merge files.
    ///
    /// A nested `dir-merge .filt2` inside `bar/.filt` registers `.filt2` for
    /// lookup in every subdirectory entered beneath `bar/` (upstream:
    /// `parse_filter_str()`, exclude.c:1573-1582). The [`DirectoryFilterGuard`]
    /// pops the frame on drop.
    dir_merge: DirectoryFilterHandles,
    /// Destination-side per-directory merge filter stacks, maintained ONLY by
    /// the delete pass (`enter_destination_for_deletion`) and read ONLY by the
    /// deletion decision (`allows_deletion`). This is a SEPARATE chain from the
    /// source-side `dir_merge`, mirroring upstream's isolated `delete_filt`
    /// list: the receiver's delete pass loads per-dir merge files from the
    /// DESTINATION tree and never perturbs the sender `filter_list`.
    ///
    /// upstream: generator.c:349 `delete_in_dir()` calls `change_local_filter_dir()`
    /// (exclude.c:974), which pops filters at depth > current, and
    /// `push_local_filters()` (exclude.c:858) loads this destination directory's
    /// rules, keeping inherited rules in `lp->head` an arbitrary number of indices
    /// deep.
    delete_dir_merge: DirectoryFilterHandles,
    /// Persistent depth-keyed stack of held destination delete-filter guards.
    ///
    /// Mirrors upstream `change_local_filter_dir`'s static `filt_array` +
    /// `cur_depth`: as the delete pass visits destination directories in
    /// depth-first order, ancestor guards stay alive so a parent directory's
    /// `.rsync-filter` rules inherit into subdirectories at delete time. The
    /// `usize` is the directory's destination-relative depth; entries are
    /// pushed at increasing depth and popped (deepest first) when the pass
    /// revisits an equal-or-shallower depth. During a `--delete-during`/`Before`
    /// pass the destination merge files are not present yet (they arrive with
    /// the transfer), so the loaded frames are empty and nothing is protected -
    /// matching upstream, which is why the manual recommends `--delete-after`.
    delete_filter_chain: RefCell<Vec<(usize, DirectoryFilterGuard)>>,
    observer: Option<&'a mut dyn LocalCopyRecordHandler>,
    deferred_ops: DeferredOperationQueue,
    timeout: Option<Duration>,
    stop_deadline: Option<Instant>,
    stop_at: Option<SystemTime>,
    last_progress: Instant,
    destination_root: PathBuf,
    /// The destination root as the metadata appliers see it: shared by every
    /// apply of this transfer so the root directory is opened once, the way
    /// upstream `change_dir()`s into it once (`main.c` `get_local_name()`).
    metadata_destination_root: Arc<::metadata::DestinationRoot>,
    /// Confinement anchor for source-file content reads: the directory the
    /// sender would `chdir` into for the operand currently being walked.
    ///
    /// `None` before the first operand and for any operand whose anchor cannot
    /// be determined, in which case the open degrades to the `O_NOFOLLOW` leaf
    /// rule alone. Set per operand because each source argument has its own
    /// transfer root. upstream: `rsync-3.5.2/sender.c:700-714` opens file content
    /// through the confined held-ancestor-dirfd stack anchored at the transfer
    /// root, so a parent component flipped to a symlink is refused.
    source_anchor: Option<PathBuf>,
    /// Every anchor walked so far, held by the directory identity it had
    /// when its operand was reached.
    ///
    /// upstream: `rsync-3.5.2/flist.c:2978-2980` remembers each source root
    /// by dev/ino, and `flist.c:328-329` refuses a root that changed since
    /// (reached from the sender's open at `sender.c:695`).
    source_roots: fast_io::SourceRoots,
    /// The held `--files-from` base the current operand's entries resolve
    /// beneath through the ownership walk; `None` whenever
    /// `filesfrom_owner_walk_active()` does not hold.
    #[cfg(unix)]
    files_from_base: Option<fast_io::FilesFromBase>,
    /// Number of leading path components in `relative` that represent the
    /// transfer root name (e.g. the source directory name when copying
    /// without a trailing slash).  These components inflate the depth
    /// visible to `symlink_target_is_safe` and must be excluded when
    /// computing the safety-relative path for `--safe-links` /
    /// `--copy-unsafe-links`.
    safety_depth_offset: usize,
    /// Whether to use the buffer pool for I/O operations (runtime toggle).
    /// When `true`, buffers are acquired from the shared pool for reuse.
    /// When `false`, a fresh `Vec` is allocated for each transfer.
    use_buffer_pool: bool,
    /// Shared buffer pool for file I/O operations.
    buffer_pool: Arc<BufferPool>,
    /// Deferred filesystem sync manager.
    deferred_sync: DeferredSync,
    /// Cache of prefetched file checksums for parallel checksum mode.
    checksum_cache: Option<super::executor::ChecksumCache>,
    /// Destination `lstat` metadata gathered during checksum-mode prefetch,
    /// keyed by on-disk destination path. In `--checksum` mode the prefetch
    /// already lstats every candidate destination to read its size; storing it
    /// here lets `copy_file` reuse that lstat instead of issuing a second one,
    /// matching upstream's single generator `link_stat` per destination. Empty
    /// outside checksum mode, so the non-checksum path keeps its own lstat.
    destination_metadata_cache: HashMap<PathBuf, fast_io::EntryMetadata>,
    /// The confined destination `lstat` a hard-link group member's check
    /// just took (`None` inside: the name is missing), handed to the
    /// `copy_file` that follows for that same entry and dropped after it.
    ///
    /// upstream: generator.c:1782 - one stat per entry serves the hard-link
    /// park at generator.c:2253-2258 and the transfer.
    member_destination_stat: Option<(PathBuf, Option<fast_io::EntryMetadata>)>,
    /// Set by a general I/O error found while walking the source (the
    /// file-list phase). It gates every delete pass, because upstream's
    /// generator sees file-list errors as each list arrives.
    // upstream: flist.c:2747, flist.c:3081 - MSG_IO_ERROR after each file list
    walk_io_error: bool,
    /// Set by a general I/O error raised while sending an entry the walk had
    /// already listed (a source that cannot be opened or read). It gates only
    /// the `--delete-after` pass: upstream's sender reports it once the whole
    /// send loop has finished, after every walk-time deletion was decided.
    // upstream: sender.c:819-820 - send_msg_int(MSG_IO_ERROR, io_error)
    transfer_io_error: bool,
    /// Guards the one-shot "IO error encountered -- skipping file deletion"
    /// notice. Upstream prints it exactly once (guarded by a static
    /// `already_warned`) the first time the delete pass is skipped because a
    /// general I/O error occurred without `--ignore-errors`.
    // upstream: generator.c:322 static int already_warned
    io_error_delete_warning_emitted: bool,
    /// Set when a source file ended before the length this transfer was sized
    /// from - it shrank after the file list recorded it. Drives the final
    /// `RERR_PARTIAL` (exit 23) exit code without aborting the remaining
    /// file-list entries.
    // upstream: sender.c:797-805 - `unmap_file()` returns the status
    // `map_ptr()` recorded, and the sender sets `io_error |= IOERR_GENERAL`
    // plus one `read errors mapping %s` line before continuing.
    source_read_error: bool,
    /// Monotonic count of `record_source_read_error` calls. The sticky flag
    /// above cannot tell one file's short read from an earlier file's, so the
    /// transfer executor snapshots this counter around a copy pass to decide
    /// whether THIS pass read a source that shrank and must be redone.
    // upstream: the per-file equivalent is `mbuf->status` handed back by
    // `unmap_file()` (fileio.c:427) - per-map, not global.
    source_read_events: u64,
    /// Whether the file being copied has received literal data yet, armed with
    /// the `--partial` promotion that data earns.
    // upstream: cleanup.c:88 `cleanup_got_literal`
    literal_latch: LiteralLatch,
    /// Set when a source entry was dropped from the file list with a
    /// diagnostic: an `--iconv` filename that could not be strictly transcoded,
    /// or a `--copy-links` referent that could not be stat'ed. Drives the final
    /// `RERR_PARTIAL` (exit 23) exit code, mirroring upstream's
    /// `io_error |= IOERR_GENERAL` at both sites.
    // upstream: flist.c:2021-2023 send_file_name(), flist.c:1696-1699 make_file()
    flist_io_error: bool,
    /// Set when a file entry could not be materialised because the operation is
    /// unsupported on this platform without privilege (currently a Windows file
    /// symbolic link created by an unprivileged user without Developer Mode).
    /// The entry is skipped with a warning and this flag drives the final
    /// `RERR_PARTIAL` (exit 23) exit code, mirroring upstream's `FERROR_XFER`
    /// handling of a failed `do_symlink()`.
    unsupported_operation_skipped: bool,
    /// Set when a `--remove-source-files` source was refused (it changed since
    /// it was copied, or it is the very inode just written to the destination)
    /// or its unlink failed. The entry is left in place and the run continues,
    /// but this flag drives the final `RERR_PARTIAL` (exit 23) exit code,
    /// mirroring upstream `successful_send()` where every such `FERROR_XFER`
    /// sets `got_xfer_error` without aborting the transfer.
    // upstream: sender.c:404 successful_send(); log.c:418 got_xfer_error
    sender_remove_error: bool,
    /// Set when a directory obstacle could not be removed to make way for an
    /// incoming regular file, symlink, or special. That one entry is skipped
    /// and the run continues, but this flag drives the final `RERR_PARTIAL`
    /// (exit 23) exit code, mirroring upstream's `could not make way for %s
    /// %s` at `FERROR_XFER`.
    // upstream: delete.c:283-285; log.c:417-418 got_xfer_error
    make_way_error: bool,
    /// Children of directory obstacles that `--max-delete` refused to delete,
    /// reported in the run's `Deletions stopped due to --max-delete limit`
    /// warning.
    // upstream: delete.c:35 skipped_deletes; generator.c:2996-2999
    skipped_deletes: u64,
    /// Set when `atomic_create()` could not make a FIFO, socket, device node,
    /// symlink, or hard link. The entry is skipped and the run continues, but
    /// this flag drives the final `RERR_PARTIAL` (exit 23) exit code.
    // upstream: generator.c:2533-2565, hlink.c:500; log.c:417-418 got_xfer_error
    create_error: bool,
    /// Set when the delete emitter reported a genuine swallowed unlink/rmdir
    /// error during the recursive peel (an `EACCES` and friends the walker
    /// logged and stepped over). The pass keeps deleting the rest of the
    /// tree, but this flag drives the final `RERR_PARTIAL` (exit 23) exit
    /// code, mirroring upstream `delete.c:264-267` where each such
    /// `rsyserr(FERROR_XFER, ...)` sets `got_xfer_error` (log.c:337-338)
    /// without aborting the pass.
    delete_io_error: bool,
    /// `true` when the active plan carries more than one source operand.
    /// Gates the cross-source bookkeeping below and, while
    /// [`Self::cross_source_ready`] is false, switches `--delete-during` to a
    /// deferred sweep so the per-source keep lists can be merged before any
    /// extraneous unlink fires; upstream achieves the same result by sharing
    /// a single flist across sources.
    multi_source: bool,
    /// Cross-source protection for multi-source delete sweeps, keyed by the
    /// absolute destination directory: the entry names every OTHER source
    /// operand contributes to that directory. This is the local-copy stand-in
    /// for upstream's merged flist, which makes every source's entries visible
    /// to every `delete_in_dir()` call (flist.c:2739 send_file_list accumulates
    /// all operands into ONE list; generator.c:1924-1927 sweeps against it).
    /// Populated by the sources orchestrator before any operand is walked, so
    /// a sweep can never unlink an entry a sibling source supplies - in either
    /// operand order.
    cross_source_keep: HashMap<PathBuf, Vec<OsString>>,
    /// `true` once [`Self::cross_source_keep`] has been populated for this run.
    /// While `false` (single-source runs need no protection map; `--relative`
    /// operand shapes are not modelled by the pre-scan) multi-source
    /// `--delete-during` keeps its legacy downgrade to a deferred sweep.
    cross_source_ready: bool,
    /// Destination directories whose immediate `--delete-before`/`--delete`
    /// (during) sweep has already run. In a multi-source transfer two operands
    /// can map to the SAME destination directory (e.g. `srcA/ srcB/ dest/`
    /// both walk `dest/`); upstream sweeps each merged-flist directory exactly
    /// once (generator.c:1924-1927), so the second visit must not re-sweep -
    /// under `--dry-run` a re-sweep would even report the same deletion twice.
    swept_directories: HashSet<PathBuf>,
    /// Absolute destination paths already produced by an earlier source
    /// operand in this multi-source run. upstream: flist.c:3618-3636
    /// flist_sort_and_clean() drops a later duplicate name from the merged
    /// list ("Otherwise keep the first one"), so the FIRST operand's copy
    /// wins and the duplicate is neither transferred nor itemized. A later
    /// source's same-destination non-directory entry is skipped silently.
    claimed_destinations: HashSet<PathBuf>,
    /// `--backup-dir` chain validated by this session's previous backup.
    /// upstream: backup.c:88-99 copy_valid_path() static `backup_dir_buf`.
    backup_dir_cache: BackupDirCache,
    /// Cache of parent directories whose existence has been verified, mapping
    /// each verified parent to its filesystem device id once resolved.
    /// Eliminates redundant `statx` syscalls when many files share the same
    /// parent (e.g. 10K files in one directory → 1 stat instead of 10K): the
    /// existence check is skipped on cache hit, and the parent's device id -
    /// invariant across sibling files - is memoized for the Linux FICLONE fast
    /// path's same-filesystem gate. `None` means verified but device not yet
    /// resolved.
    verified_parents: HashMap<PathBuf, Option<u64>>,
    /// Relative paths of implied parent directories already surfaced as flist
    /// entries during this transfer (`--relative`). Upstream's
    /// `send_implied_dirs()` (flist.c:2444) relies on `lastpath` plus
    /// `flist_sort_and_clean()` deduplication so each implied ancestor appears
    /// once even when several source args share a prefix; this set reproduces
    /// that single-emission guarantee for the local-copy itemize/stats/verbose
    /// stream, which never builds a shared sorted flist.
    emitted_implied_dirs: HashSet<PathBuf>,
    /// SOURCE filesystem paths of `--relative` directory operands whose entire
    /// subtree has already been walked recursively during this transfer. A later
    /// operand whose own source equals or descends from one of these is wholly
    /// redundant - every flist entry it would produce (its implied parents,
    /// itself, and its recursive contents) was already emitted by the covering
    /// operand. Keyed on the source path, not the destination-relative root:
    /// distinct sources can carry the same relative suffix (e.g.
    /// `-R down/3/deep extra/./down/3/deep/extra.added.value`), and upstream keeps
    /// the distinct file because no earlier flist entry produced it. Upstream
    /// reaches the same collapse by building one shared flist across all source
    /// args and then deduplicating in `flist_sort_and_clean()` (flist.c:3561); the
    /// streaming local-copy executor never materialises that shared list, so this
    /// ordered set of covering source roots reproduces the dedup. Kept as a `Vec`
    /// because the covering test is an ancestor (path-prefix) match, not an exact
    /// lookup, and the operand count is tiny.
    expanded_source_roots: Vec<PathBuf>,
    /// Protocol flist encoder for batch mode.
    ///
    /// When batch mode is active, file entries are encoded using the protocol
    /// wire format (same as network transfers) so the batch file body matches
    /// upstream rsync's raw stream tee. The writer maintains cross-entry
    /// compression state (name prefix sharing, same-mode flags, etc.).
    batch_flist_writer: Option<FileListWriter>,
    /// Per-file delta data accumulator for the current file being captured.
    /// Reset at each `begin_batch_file_delta()`, contents moved to
    /// `batch_delta_entries` at `finalize_batch_file_delta()`.
    ///
    /// Contains iflags + sum_head + tokens + checksum (but NOT the NDX,
    /// which is written at flush time after sort-order mapping).
    batch_delta_buf: Option<io::Cursor<Vec<u8>>>,
    /// Completed per-file delta entries: (traversal_index, data).
    /// Data contains iflags + sum_head + tokens + checksum without NDX.
    /// NDX is computed from sort-order mapping at flush time.
    batch_delta_entries: Vec<(i32, Vec<u8>)>,
    /// Basis block geometry the current file's delta body is being built
    /// against, and the offset of the reserved sum_head slot inside
    /// `batch_delta_buf`.
    ///
    /// `begin_batch_file_delta()` reserves the slot with the whole-file head,
    /// the delta executor records the real geometry through
    /// `record_batch_delta_geometry()`, and `finalize_batch_file_delta()`
    /// patches the slot. Emitting the head before the body is composed is what
    /// let `--write-batch` advertise `count=0` ahead of block-match tokens.
    ///
    /// upstream: `io.c:write_sum_head()`; `receiver.c:586-588` rejects a block
    /// index that the advertised count cannot cover.
    batch_delta_sum_head: protocol::wire::SumHead,
    /// Byte offset of the reserved sum_head inside `batch_delta_buf`.
    batch_delta_sum_head_offset: usize,
    /// Byte offset of the reserved iflags word inside `batch_delta_buf`,
    /// or `None` when the current file's protocol predates iflags (< 29)
    /// and `begin_batch_file_delta()` wrote no iflags word to patch.
    ///
    /// `begin_batch_file_delta()` reserves the slot with the bare
    /// `ITEM_TRANSFER` bit; `record_batch_is_new()` patches in `ITEM_IS_NEW`
    /// once `copy_file()` knows whether the destination pre-existed.
    ///
    /// upstream: `sender.c:477 write_ndx_and_attrs()` re-emits the exact
    /// iflags word the generator computed in `generator.c:517 itemize()`,
    /// and `sender.c:587,625` count `stats.created_files` only when
    /// `ITEM_IS_NEW` is set in that word.
    batch_delta_iflags_offset: Option<usize>,
    /// `(entry, offset)` of the iflags word of the delta entry
    /// `finalize_batch_file_delta()` completed last, until the file's record
    /// ORs its `ITEM_REPORT_*` bits into it.
    ///
    /// upstream: `generator.c:554-585 itemize()` computes the report bits from
    /// the destination stat; oc knows them only once the record is built,
    /// which every executor does after finalizing the delta entry.
    batch_report_slot: Option<(usize, usize)>,
    /// File checksum of a whole-file run, fed by the literal tokens as the
    /// run is recorded so `finalize_batch_file_delta()` need not read the
    /// source again. `None` for a delta, whose tokens do not cover every byte.
    ///
    /// upstream: match.c:439-488 sums the file in the pass that sends it.
    batch_whole_file_sum: Option<FileSum>,
    /// Whole-file records of a batch that is written after the walk, kept as
    /// their head only and rebuilt from the source when their NDX comes up,
    /// keyed by traversal index.
    batch_deferred: HashMap<i32, DeferredRecord>,
    /// What itemize() reports for each hardlink member, by traversal index,
    /// for the follower records of a batch written after the walk.
    batch_hlink_members: HashMap<i32, crate::local_copy::batch_order::Follower>,
    /// The hardlink member being copied without capture, until its copy
    /// reports how its destination changed.
    batch_hlink_member: Option<crate::local_copy::batch_order::Follower>,
    /// Whether the copy of the current hardlink member moved its data.
    batch_hlink_data_copied: bool,
    /// Owner uids, then group gids, in first-seen send order, for the id lists
    /// that follow a non-INC_RECURSE batch file list.
    ///
    /// upstream: `flist.c:791-801 send_file_entry()` calls `add_uid()`/
    /// `add_gid()` per entry; `uidlist.c:388-406 send_one_list()` replays that
    /// order with each id's name.
    batch_owner_ids: [Vec<u32>; 2],
    /// The directory whose listing the walk is reading, as its file-list
    /// name (`.` for the transfer root and outside any listing).
    batch_listing_dir: PathBuf,
    /// Directories (file-list names) whose listing raised a sender-side
    /// `io_error`, in the order they failed.
    ///
    /// upstream: `flist.c:2647-2701 send_extra_file_list()` - the error rides
    /// the end marker of the list being built when it happened, so under
    /// INC_RECURSE the replaying generator skips deletions from that list on
    /// (generator.c delete_in_dir) rather than from the first one.
    batch_flist_error_dirs: Vec<PathBuf>,
    /// Sort metadata for each flist entry in traversal order: (name_bytes, is_dir).
    /// Used to compute the traversal→sorted index mapping that upstream's
    /// `flist_sort_and_clean()` produces after reading the batch flist.
    batch_entry_sort_data: Vec<(Vec<u8>, bool)>,
    /// `(st_dev, st_ino)` to the traversal index of the entry that first
    /// carried that inode, for `--write-batch -H`.
    ///
    /// upstream: `flist.c:828-854 send_file_entry()` consults `idev_find()`
    /// for every non-directory with `st_nlink > 1`; a miss makes the entry the
    /// group leader (`XMIT_HLINK_FIRST`) and records its index, a hit makes it
    /// a follower carrying the leader's index.
    batch_hlink_first_ndx: HashMap<(u64, u64), i32>,
    /// Hardlink group number per flist entry in traversal order, `None` for
    /// entries outside any cluster.
    ///
    /// upstream: `flist.c:1564-1570 recv_file_entry()` stores the same value in
    /// `F_HL_GNUM`; `hlink.c:match_gnums()` then transfers only the
    /// sorted-first member of each group, so the batch must carry delta data
    /// for that member alone.
    batch_entry_hlink_gnum: Vec<Option<i32>>,
    /// Flist entries in traversal order, held back when the batch records
    /// `CF_INC_RECURSE`: the incremental layout groups entries by directory,
    /// so none can be written before the walk ends.
    batch_pending_entries: Vec<protocol::flist::FileEntry>,
    /// Source ACLs of `batch_pending_entries`, index for index; empty unless
    /// the batch records `--acls`.
    batch_pending_acls: Vec<Option<BatchSourceAcl>>,
    /// The `ITEM_REPORT_XATTR` value block of the entry captured last, written
    /// after that entry's iflags; `None` when its xattrs match the destination.
    batch_xattr_report: Option<Vec<u8>>,
    /// The ACL and xattrs the sender half read for the entry being copied.
    entry_attrs: SourceAttrs,
    /// Traversal index to wire NDX once an incremental batch file list has
    /// been written; `None` for a flat list, whose NDX is the sorted index.
    batch_traversal_to_ndx: Option<Vec<i32>>,
    /// Number of file lists in the batch: 1 for a flat list.
    batch_list_count: usize,
    /// Encoded sub-lists of an incremental batch file list not yet written,
    /// in send order; the last carries `NDX_FLIST_EOF`.
    batch_pending_sublists: Vec<Vec<u8>>,
    /// The incremental layout of the batch file list, once planned.
    batch_list_plan: Option<protocol::flist::SubListPlan>,
    /// Traversal index of the current file being delta-captured.
    batch_current_delta_idx: i32,
    /// Traversal index of the entry being itemized, set when its file-list
    /// entry is matched to its transfer; delta and itemize records go out
    /// under it.
    batch_entry_index: i32,
    /// The streamed incremental file lists and their records, when the run's
    /// list mode streams.
    batch_stream: Option<super::batch_order::BatchStream>,
    /// The `--fuzzy` candidates of the destination directory the walk is in,
    /// read once per directory for the hard-link group decisions.
    pub(super) fuzzy_dirlist: matching::FuzzyDirlist,
    /// Directories a streamed batch listed ahead of the walk.
    batch_prescan: Option<crate::local_copy::BatchPrescan>,
    /// Whether the current file's sum_head is final: the delta path has
    /// recorded its basis geometry.
    batch_delta_head_final: bool,
    /// Zero-based file-list index counter for batch NDX framing.
    /// Incremented in `capture_batch_file_entry()` for every entry (dirs,
    /// files, symlinks, etc.) to match the upstream flist numbering.
    batch_flist_index: i32,
    /// NDX codec for writing file indices to the batch delta stream.
    /// Persists across files to maintain delta-encoding state (proto >= 30).
    batch_ndx_codec: Option<protocol::codec::NdxCodecEnum>,
    /// Compressed-token encoder for the batch delta stream.
    ///
    /// The run's one `-z` token stream; `None` without `-z`, which keeps the
    /// plain `token.c:simple_send_token()` framing byte-for-byte.
    token_stream: Option<TokenStream>,
    /// Wire model for the `sent`/`received` totals, built only when the run
    /// prints them.
    wire_tally: Option<WireTally>,
    /// Reusable buffer for directory enumeration in `read_directory_entries_sorted`.
    ///
    /// Cleared and refilled at each directory level, avoiding a fresh heap
    /// allocation for the intermediate `(OsString, PathBuf)` collection per
    /// directory during recursive traversal.
    readdir_buf: Vec<(OsString, PathBuf)>,
}

/// Path and type context for metadata finalization.
///
/// Groups the source path, optional relative path, file type, and whether the
/// destination previously existed - all describing the "where and what" of the
/// entry being finalized. Extracted from [`FinalizeMetadataParams`] to reduce
/// parameter count.
pub(crate) struct MetadataPathContext<'a> {
    pub(crate) source: &'a Path,
    pub(crate) relative: Option<&'a Path>,
    pub(crate) file_type: fs::FileType,
    pub(crate) destination_previously_existed: bool,
}

/// Parameters for the metadata-and-finalize step after writing a file.
///
/// Bundles the source metadata, option flags, and platform-specific handles
/// needed by [`CopyContext::apply_metadata_and_finalize`].
pub(crate) struct FinalizeMetadataParams<'a> {
    metadata: &'a fs::Metadata,
    metadata_options: MetadataOptions,
    mode: LocalCopyExecution,
    path_context: MetadataPathContext<'a>,

    /// Pre-transfer destination metadata captured before the temp-file
    /// rename. Mirrors upstream's `stat_mode` argument to `dest_mode()`:
    /// `Some(meta)` when the destination existed at transfer start;
    /// `None` for a brand-new destination. Used by
    /// [`::metadata::apply_dest_mode_pre_transfer`] to reproduce the
    /// upstream `receiver.c:1208` + `rsync.c:504` `set_file_attrs()` chmod-on-rename loop.
    pre_transfer_meta: Option<&'a fast_io::EntryMetadata>,

    /// The sender half's ACL and xattrs, carried by a delayed update; `None`
    /// takes the entry being copied now.
    source_attrs: Option<SourceAttrs>,

    #[cfg(unix)]
    fd: Option<std::os::fd::BorrowedFd<'a>>,

    #[cfg(all(unix, feature = "xattr"))]
    preserve_xattrs: bool,

    #[cfg(all(any(unix, windows), feature = "acl"))]
    preserve_acls: bool,
}

impl<'a> FinalizeMetadataParams<'a> {
    pub(crate) const fn new(
        metadata: &'a fs::Metadata,
        metadata_options: MetadataOptions,
        mode: LocalCopyExecution,
        path_context: MetadataPathContext<'a>,
        #[cfg(all(unix, feature = "xattr"))] preserve_xattrs: bool,
        #[cfg(all(any(unix, windows), feature = "acl"))] preserve_acls: bool,
    ) -> Self {
        Self {
            metadata,
            metadata_options,
            mode,
            path_context,
            pre_transfer_meta: None,
            source_attrs: None,
            #[cfg(unix)]
            fd: None,
            #[cfg(all(unix, feature = "xattr"))]
            preserve_xattrs,
            #[cfg(all(any(unix, windows), feature = "acl"))]
            preserve_acls,
        }
    }

    /// Attach an open file descriptor for fd-based metadata operations.
    #[cfg(unix)]
    pub(crate) const fn with_fd(mut self, fd: std::os::fd::BorrowedFd<'a>) -> Self {
        self.fd = Some(fd);
        self
    }

    /// Attach the pre-transfer destination metadata so the apply path can
    /// reproduce upstream `dest_mode()` semantics for the chmod-on-rename
    /// loop.
    pub(crate) const fn with_pre_transfer_meta(
        mut self,
        pre_transfer_meta: Option<&'a fast_io::EntryMetadata>,
    ) -> Self {
        self.pre_transfer_meta = pre_transfer_meta;
        self
    }
}

/// Byte-level statistics from a single file copy (literal and optional
/// compressed sizes, plus the 4 KiB logical blocks written).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct FileCopyOutcome {
    literal_bytes: u64,
    matched_bytes: u64,
    compressed_bytes: Option<u64>,
    touched_blocks: u64,
    verification_failed: bool,
}

/// Matched-byte count for copy paths that never match a basis block.
///
/// A whole-file copy, a sparse whole-file copy, and an append all reach the
/// destination without consulting a signature, so nothing is "matched" even
/// though most of the resulting file may not be literal either. upstream:
/// match_sums() only reaches `matched()` (match.c:128) via `hash_search()`,
/// which is skipped when `s->count == 0` - the whole-file case - and append
/// mode zeroes `s->count` outright (match.c:431).
pub(crate) const MATCHED_NONE: u64 = 0;

impl FileCopyOutcome {
    /// Creates a new outcome with the given literal, matched, and optional
    /// compressed byte counts.
    const fn new(literal_bytes: u64, matched_bytes: u64, compressed_bytes: Option<u64>) -> Self {
        Self {
            literal_bytes,
            matched_bytes,
            compressed_bytes,
            touched_blocks: 0,
            verification_failed: false,
        }
    }

    /// Marks a delta pass whose output failed upstream's whole-file check.
    ///
    /// upstream: receiver.c:534 - `recv_ok` is 0 when the receiver's sum of
    /// the reconstructed file differs from the sender's.
    pub(crate) const fn with_verification_failed(mut self, failed: bool) -> Self {
        self.verification_failed = failed;
        self
    }

    /// Reports whether the pass failed verification and must be redone.
    pub(crate) const fn verification_failed(self) -> bool {
        self.verification_failed
    }

    /// Attaches the number of distinct 4 KiB logical blocks the copy wrote.
    ///
    /// upstream: fileio.c:218-243 track_block_touches() - counted per write,
    /// never for seeked sparse holes or in-place matched blocks.
    pub(crate) const fn with_touched_blocks(mut self, touched_blocks: u64) -> Self {
        self.touched_blocks = touched_blocks;
        self
    }

    /// Sets the file's compressed size, known once its token stream is ended.
    pub(crate) const fn with_compressed_bytes(mut self, compressed_bytes: Option<u64>) -> Self {
        self.compressed_bytes = compressed_bytes;
        self
    }

    /// Returns the number of distinct 4 KiB logical blocks the copy wrote.
    pub(crate) const fn touched_blocks(self) -> u64 {
        self.touched_blocks
    }

    /// Returns the number of literal (unmatched) bytes transferred.
    pub(crate) const fn literal_bytes(self) -> u64 {
        self.literal_bytes
    }

    /// Returns the number of bytes supplied by block matches against the basis.
    ///
    /// Reported by the copy paths that actually emit matches, never inferred
    /// from the file size. upstream: match.c:144 - `stats.matched_data` grows
    /// only inside `matched()`, so a whole-file copy and an append both leave
    /// it at zero even though most of their bytes were not literal.
    pub(crate) const fn matched_bytes(self) -> u64 {
        self.matched_bytes
    }

    /// Returns the compressed byte count, if compression was used.
    pub(crate) const fn compressed_bytes(self) -> Option<u64> {
        self.compressed_bytes
    }
}

/// Describes a block matched against the existing destination during delta copy.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MatchedBlock<'a> {
    descriptor: &'a SignatureBlock,
    canonical_length: usize,
}

impl<'a> MatchedBlock<'a> {
    /// Creates a matched block descriptor from a [`SignatureBlock`] and its canonical length.
    const fn new(descriptor: &'a SignatureBlock, canonical_length: usize) -> Self {
        Self {
            descriptor,
            canonical_length,
        }
    }

    /// Returns the matched [`SignatureBlock`].
    const fn descriptor(&self) -> &'a SignatureBlock {
        self.descriptor
    }

    /// Calculates the byte offset of the block within the destination file.
    const fn offset(&self) -> u64 {
        self.descriptor
            .index()
            .saturating_mul(self.canonical_length as u64)
    }
}

// Groups deferred filesystem operations that execute after file content transfers.
//
// Three tiers of deferred work:
// 1. Deletions - directory cleanup with exclusion lists
// 2. Updates - metadata/permission application to finalized files
// 3. Created entries - tracking for RAII rollback on timeout errors

/// A symlink deferred by `--delay-symlinks` until after regular files and
/// `--delay-updates` renames are in place.
pub(crate) struct DeferredSymlink {
    pub(crate) source: PathBuf,
    pub(crate) destination: PathBuf,
    pub(crate) metadata: fs::Metadata,
    pub(crate) metadata_options: MetadataOptions,
    pub(crate) relative: Option<PathBuf>,
}

#[derive(Default)]
pub(crate) struct DeferredOperationQueue {
    /// Pending directory deletions with keep-lists.
    pub(crate) deletions: Vec<DeferredDeletion>,
    /// Pending metadata/permission updates for transferred files.
    pub(crate) updates: Vec<DeferredUpdate>,
    /// Pending symlinks deferred by `--delay-symlinks`.
    pub(crate) symlinks: Vec<DeferredSymlink>,
    /// Staging directories (`.~tmp~`) created by `--delay-updates` for cleanup.
    pub(crate) delay_staging_dirs: HashSet<PathBuf>,
    /// Newly created paths tracked for rollback on timeout errors.
    pub(crate) created_entries: Vec<CreatedEntry>,
    /// Transferred directories with the metadata a single final pass
    /// (`touch_up_dirs`) re-applies after every late in-directory mutation
    /// (delayed-update renames, deletions, backups) has run.
    ///
    /// Each entry carries the source mtime (so directory timestamps survive the
    /// wall-clock bump those mutations cause) and, for directories whose real
    /// mode lacks owner write, the restricted mode to reinstate last. The
    /// directory is kept temporarily writable during the transfer so the
    /// deferred deletions/updates can still write into it.
    ///
    /// upstream: generator.c:2609 `touch_up_dirs()`; generator.c:2828
    /// `need_retouch_dir_times`; generator.c:2594 `fix_dir_perms`.
    pub(crate) finalized_dirs: Vec<FinalizedDir>,
}

/// A directory recorded during traversal for the final `touch_up_dirs` pass.
///
/// upstream: generator.c:2609-2655 `touch_up_dirs()` restores the real mode
/// (`fix_dir_perms`) and re-sets tweaked mtimes after the delayed-update and
/// deletion phases complete.
pub(crate) struct FinalizedDir {
    /// Destination directory path.
    pub(crate) path: PathBuf,
    /// Source mtime to re-apply when times are preserved; `None` otherwise.
    pub(crate) mtime: Option<filetime::FileTime>,
    /// Real (restricted) mode to reinstate last for a directory that was kept
    /// writable during the transfer; `None` when no restore is needed. Only
    /// populated on Unix, where directory-execute traversal semantics apply.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) restore_mode: Option<u32>,
}

/// A directory deletion deferred until after the transfer phase completes.
///
/// Two flavours share this queue:
/// - `--delete-after` / the multi-source `During`->`After` downgrade leave
///   `decided` as `None`: the flush re-scans the destination and evaluates the
///   filter chain THEN (the destination merge files are present by then).
/// - `--delete-delay` sets `decided` to the plan computed during the walk, when
///   the destination merge files were still absent; the flush executes that plan
///   verbatim without re-scanning or re-filtering. upstream: generator.c:199
///   `remember_delete` vs the `do_delete_pass` rescan (generator.c:364).
pub(crate) struct DeferredDeletion {
    pub(crate) destination: PathBuf,
    pub(crate) relative: Option<PathBuf>,
    pub(crate) keep: Vec<OsString>,
    pub(crate) decided: Option<crate::delete::DeletePlan>,
}

/// Owned path and type context for deferred metadata finalization.
///
/// Owned equivalent of [`MetadataPathContext`] for storing in [`DeferredUpdate`]
/// where the paths must outlive the original references.
pub(crate) struct OwnedPathContext {
    pub(crate) source: PathBuf,
    pub(crate) relative: Option<PathBuf>,
    pub(crate) file_type: fs::FileType,
    pub(crate) destination_previously_existed: bool,
}

/// A file update deferred for `--delay-updates` mode, holding the write guard
/// and metadata needed to commit the staged file to its final location.
pub(crate) struct DeferredUpdate {
    guard: DestinationWriteGuard,
    metadata: fs::Metadata,
    metadata_options: MetadataOptions,
    mode: LocalCopyExecution,
    path_context: OwnedPathContext,
    destination: PathBuf,
    source_attrs: SourceAttrs,
    #[cfg(all(unix, feature = "xattr"))]
    preserve_xattrs: bool,
    #[cfg(all(any(unix, windows), feature = "acl"))]
    preserve_acls: bool,
}

impl DeferredUpdate {
    #[allow(clippy::too_many_arguments)]
    pub(crate) const fn new(
        guard: DestinationWriteGuard,
        metadata: fs::Metadata,
        metadata_options: MetadataOptions,
        mode: LocalCopyExecution,
        path_context: OwnedPathContext,
        destination: PathBuf,
        source_attrs: SourceAttrs,
        #[cfg(all(unix, feature = "xattr"))] preserve_xattrs: bool,
        #[cfg(all(any(unix, windows), feature = "acl"))] preserve_acls: bool,
    ) -> Self {
        Self {
            guard,
            metadata,
            metadata_options,
            mode,
            path_context,
            destination,
            source_attrs,
            #[cfg(all(unix, feature = "xattr"))]
            preserve_xattrs,
            #[cfg(all(any(unix, windows), feature = "acl"))]
            preserve_acls,
        }
    }
}

/// A filesystem entry created during the transfer, tracked for rollback on
/// timeout or error.
#[derive(Clone, Debug)]
pub(crate) struct CreatedEntry {
    pub(crate) path: PathBuf,
    pub(crate) kind: CreatedEntryKind,
}

/// The type of filesystem entry created during a transfer.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CreatedEntryKind {
    File,
    Directory,
    Symlink,
    Fifo,
    // REASON: device nodes are only created on Unix; non-Unix receivers skip
    // device-node creation entirely, so this variant is never
    // constructed there.
    #[cfg_attr(not(unix), allow(dead_code))]
    Device,
    HardLink,
}

/// Strategy used to place an existing destination into the backup
/// location. Mirrors upstream rsync's `make_backup` success branches
/// (HLINK / RENAME / COPY / SYMLINK / DEVICE) for `--debug=BACKUP`
/// reporting; oc-rsync's local-copy executor exercises HLINK (same-fs
/// backup, the default when the caller doesn't prefer a rename), RENAME
/// (delete-pass callers that prefer a rename, and the hard-link fallback),
/// COPY (cross-device fallback for regular files), SYMLINK (cross-device
/// fallback for symlinks), and DEVICE (cross-device fallback for
/// device/FIFO/socket nodes, recreated via mknod).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackupStrategy {
    HardLink,
    Rename,
    Copy,
    Symlink,
    // Constructed only by the `#[cfg(unix)]` device/FIFO/socket mknod backup
    // path; on non-Unix targets it is matched but never built.
    #[cfg_attr(not(unix), allow(dead_code))]
    Device,
}

include!("context_impl/state.rs");
include!("context_impl/batch_setup.rs");
include!("context_impl/token_stream.rs");
include!("context_impl/link_dest.rs");
include!("context_impl/backup.rs");
include!("context_impl/source_attrs.rs");
include!("context_impl/deferred_updates.rs");
include!("context_impl/options/metadata.rs");
include!("context_impl/options/transfer.rs");
include!("context_impl/options/dirs.rs");
include!("context_impl/options/filter.rs");
include!("context_impl/options/batch.rs");
include!("context_impl/options/batch_stream.rs");
include!("context_impl/data_mover.rs");
include!("context_impl/wire_tally.rs");
include!("context_impl/transfer.rs");
include!("context_impl/delta_transfer.rs");
include!("context_impl/reporting.rs");

/// Outcome of loading one nested `dir-merge` file in a directory: the compiled
/// rule segment (absent when the file had no concrete rules) and any further
/// nested dir-merge rules it registered.
struct LoadedNestedDirMerge {
    segment: Option<FilterSegment>,
    nested: Vec<NestedDirMerge>,
}

/// Rewrites an anchored per-dir merge rule so its leading `/` anchor binds to
/// the merge file's directory (`relative_dir`) rather than the transfer root.
///
/// upstream: exclude.c:279 `add_rule()` - for a rule loaded via
/// `parse_filter_file` with `XFLG_ANCHORED2ABS`, a leading-`/` pattern gets the
/// directory prefix `dirbuf + module_dirlen` (length
/// `dirbuf_len - module_dirlen - 1`) prepended, so `- /file1` in `foo/.filt`
/// matches `foo/file1`. Unanchored patterns, rules with no directory context and
/// FILTRULE_ABS_PATH rules (exclude.c:297, which matches them against the
/// absolute path instead) are returned unchanged.
fn anchor_dir_merge_rule(rule: FilterRule, relative_dir: Option<&Path>) -> FilterRule {
    let Some(dir) = relative_dir.filter(|_| !rule.is_abs_path()) else {
        return rule;
    };
    if dir.as_os_str().is_empty() {
        return rule;
    }
    let Some(rest) = rule.pattern().strip_prefix(b"/").map(<[u8]>::to_vec) else {
        return rule;
    };
    // `dir` is the transfer-root-relative directory of the merge file; build the
    // anchored pattern `/<dir>/<rest>` using forward slashes (filter patterns are
    // always `/`-delimited regardless of platform separator). The pattern bytes
    // are spliced verbatim so a non-UTF-8 merge-file pattern is preserved.
    let dir_str = dir.to_string_lossy().replace('\\', "/");
    let dir_str = dir_str.trim_matches('/');
    let mut new_pattern = Vec::with_capacity(1 + dir_str.len() + 1 + rest.len());
    new_pattern.push(b'/');
    new_pattern.extend_from_slice(dir_str.as_bytes());
    if !rest.is_empty() {
        new_pattern.push(b'/');
        new_pattern.extend_from_slice(&rest);
    }
    rule.with_pattern(new_pattern)
}

/// A filter segment loaded from a runtime-registered `dir-merge` file, paired
/// with whether the originating rule inherits into subdirectories.
#[derive(Clone, Debug)]
pub(crate) struct LoadedDynamicSegment {
    /// Compiled rules loaded from the merge file in this directory.
    pub(crate) segment: FilterSegment,
    /// `true` unless the dir-merge rule carried the `n` modifier
    /// (`FILTRULE_NO_INHERIT`); inheritable segments propagate to child frames.
    pub(crate) inherit: bool,
}

/// Per-directory frame for runtime-registered `dir-merge` rules.
///
/// upstream: exclude.c:1573-1582 `parse_filter_str()` - tracks the cumulative set of nested
/// `dir-merge` directives that are active at the current traversal depth
/// (`active_rules`), and the segments produced by looking those rules up
/// against the directory being entered (`loaded_segments`). The frame is pushed by `enter_directory_for_path` and
/// popped by [`DirectoryFilterGuard`].
#[derive(Clone, Debug, Default)]
pub(crate) struct DynamicDirMergeFrame {
    /// All dynamic dir-merge rules active at this depth, inherited from the
    /// parent frame plus rules newly registered while loading this
    /// directory's merge files.
    pub(crate) active_rules: Vec<NestedDirMerge>,
    /// Filter segments loaded by resolving `active_rules` against the
    /// current directory's filesystem entries, each tagged with whether the
    /// originating dir-merge rule inherits into subdirectories.
    ///
    /// upstream: exclude.c:900 `push_local_filters` sets `lp->tail = NULL` so
    /// rules loaded at an ancestor depth stay in `lp->head` and continue to
    /// match descendants. The frame's loaded segments therefore accumulate the
    /// inheritable segments of every ancestor; segments whose rule carried the
    /// `n` modifier (`FILTRULE_NO_INHERIT`) are flagged non-inheritable and are
    /// dropped from child frames.
    pub(crate) loaded_segments: Vec<LoadedDynamicSegment>,
}

/// Shared references to the layered filter stacks, used by
/// [`DirectoryFilterGuard`] to push and pop per-directory filter rules.
#[derive(Clone)]
pub(crate) struct DirectoryFilterHandles {
    pub(crate) layers: Rc<RefCell<FilterSegmentLayers>>,
    pub(crate) ephemeral: Rc<RefCell<FilterSegmentStack>>,
    pub(crate) dynamic: Rc<RefCell<Vec<DynamicDirMergeFrame>>>,
}

impl DirectoryFilterHandles {
    /// Builds an empty per-directory filter stack bundle sized to the filter
    /// program's `dir-merge` rule count (one static layer slot per rule). Used
    /// for both the source-side and the isolated destination delete chains.
    pub(crate) fn new(program: Option<&FilterProgram>) -> Self {
        let layer_count = program.map_or(0, |p| p.dir_merge_rules().len());
        Self {
            layers: Rc::new(RefCell::new(vec![Vec::new(); layer_count])),
            ephemeral: Rc::new(RefCell::new(Vec::new())),
            dynamic: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// An independent stack in this one's current state.
    pub(crate) fn detached_copy(&self) -> Self {
        Self {
            layers: Rc::new(RefCell::new(self.layers.borrow().clone())),
            ephemeral: Rc::new(RefCell::new(self.ephemeral.borrow().clone())),
            dynamic: Rc::new(RefCell::new(self.dynamic.borrow().clone())),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only counter of per-directory-merge filter files loaded by
    /// [`CopyContext::enter_directory_for_path`]. Lets the equivalence test
    /// assert the destination-deletion scan performs O(depth) filter
    /// loads across a deep walk - one lookup per directory entered - rather than
    /// the O(depth^2) re-load a whole-ancestor rebuild would incur.
    pub(crate) static FILTER_FILE_LOAD_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Records one per-directory-merge filter-file load for the test-only counter.
#[cfg(test)]
#[inline]
pub(crate) fn record_filter_file_load() {
    FILTER_FILE_LOAD_COUNT.with(|count| count.set(count.get() + 1));
}

/// No-op on non-test builds; the counter is compiled out entirely.
#[cfg(not(test))]
#[inline]
fn record_filter_file_load() {}

/// Captured pre-clear contents of a single static filter layer index, saved so
/// a destination-deletion scan's guard can restore inherited entries that a
/// `clear` directive wiped.
///
/// upstream: exclude.c:858 `push_local_filters` seeds `lp->head` from inherited
/// rules an arbitrary number of indices deep; a `clear` directive in a
/// destination merge file discards those inherited entries at `index`, which the
/// guard's per-index pop cannot rebuild. Recording the wiped vectors before the
/// clear and restoring them after the pop leaves the source-visible state
/// byte-identical, mirroring delete.c's isolated `delete_filt` chain without
/// cloning the whole source-side stack.
struct ClearedLayerRestore {
    index: usize,
    layer: Vec<FilterSegment>,
}

/// RAII guard that reverts per-directory filter rules when dropped.
///
/// Pushing dir-merge rules into the layered filter stacks yields this guard.
/// On drop, all rules pushed for the directory are popped, restoring the
/// filter state to what it was before entering the directory.
///
/// When `cleared_restores` is non-empty (destination-deletion scans that hit a
/// `clear` directive), the guard restores those specific wiped layer indices
/// AFTER the per-index pop, so the inherited entries a `clear` discarded are
/// rebuilt and source-side state is left byte-identical - without cloning the
/// entire ancestor stack.
pub(crate) struct DirectoryFilterGuard {
    handles: DirectoryFilterHandles,
    indices: Vec<usize>,
    ephemeral_active: bool,
    dynamic_active: bool,
    cleared_restores: Vec<ClearedLayerRestore>,
}

impl DirectoryFilterGuard {
    const fn new(
        handles: DirectoryFilterHandles,
        indices: Vec<usize>,
        ephemeral_active: bool,
        dynamic_active: bool,
    ) -> Self {
        Self {
            handles,
            indices,
            ephemeral_active,
            dynamic_active,
            cleared_restores: Vec::new(),
        }
    }

    /// Attaches the pre-clear layer contents captured during a
    /// destination-deletion load so drop can restore them after the per-index
    /// pop. Empty on the source-side path.
    fn with_cleared_restores(mut self, cleared_restores: Vec<ClearedLayerRestore>) -> Self {
        self.cleared_restores = cleared_restores;
        self
    }

    /// Number of static layer indices this guard will restore on drop because a
    /// destination-side `clear` directive wiped their inherited entries.
    ///
    /// Test-only observability for the incremental-stack invariant:
    /// the per-visit restore work is proportional to the `clear` directives in
    /// the destination directory, NOT to the traversal depth. A deep tree with
    /// no `clear` therefore captures zero restore data, proving the destination
    /// scan no longer clones the whole ancestor stack (the former O(depth^2)
    /// per-walk cost).
    #[cfg(test)]
    pub(crate) fn cleared_restore_len(&self) -> usize {
        self.cleared_restores.len()
    }
}

impl Drop for DirectoryFilterGuard {
    fn drop(&mut self) {
        if self.dynamic_active {
            let mut stack = self.handles.dynamic.borrow_mut();
            stack.pop();
        }

        if self.ephemeral_active {
            let mut stack = self.handles.ephemeral.borrow_mut();
            stack.pop();
        }

        if !self.indices.is_empty() {
            let mut layers = self.handles.layers.borrow_mut();
            for index in self.indices.drain(..).rev() {
                if let Some(layer) = layers.get_mut(index) {
                    layer.pop();
                }
            }
        }

        // A destination-deletion `clear` directive wiped these
        // inherited layer indices, which the per-index pops above cannot
        // rebuild. Restore the captured pre-clear vectors LAST so the
        // source-visible state matches exactly what it was before the load.
        if !self.cleared_restores.is_empty() {
            let mut layers = self.handles.layers.borrow_mut();
            for restore in self.cleared_restores.drain(..) {
                if let Some(layer) = layers.get_mut(restore.index) {
                    *layer = restore.layer;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The XMP invariant: parallelising the per-entry deletion matcher must not
    /// change WHICH entries are deleted nor the ORDER they are emitted - only
    /// WHERE the pure `allows_deletion` decision is computed. This test feeds an
    /// identical candidate set through serial and rayon `par_iter` evaluation of
    /// the same immutable [`DeletionFilterSnapshot`] (built from a nested
    /// dir-merge fixture: a global `- *.deep` exclude plus a dynamic `- secret`
    /// segment) and asserts the decision SET and the name-sorted emission ORDER
    /// are byte-for-byte identical. If they ever diverge, the wire output would
    /// no longer match upstream rsync, so this test must fail.
    #[test]
    fn deletion_snapshot_parallel_matches_serial_set_and_order() {
        use crate::local_copy::filter_program::FilterProgramEntry;
        use filters::FilterRule;
        use rayon::prelude::*;
        use std::path::Path;

        let program = FilterProgram::new([FilterProgramEntry::Rule(FilterRule::exclude("*.deep"))])
            .expect("filter program builds");
        let mut dynamic_segment = FilterSegment::default();
        dynamic_segment
            .push_rule(FilterRule::exclude("secret"))
            .expect("dynamic rule compiles");

        let snapshot = DeletionFilterSnapshot {
            program: Some(program),
            layers: FilterSegmentLayers::new(),
            ephemeral_last: None,
            dynamic_loaded_segments: vec![LoadedDynamicSegment {
                segment: dynamic_segment,
                inherit: true,
            }],
            filter_set: None,
        };

        // A wide directory: `*.deep` and `secret` are filter-protected (must NOT
        // delete), everything else is deletable. The mix guarantees both
        // outcomes are exercised so the test can fail if either path regresses.
        let candidates: Vec<(String, bool)> = (0..200)
            .map(|i| {
                let name = if i % 3 == 0 {
                    format!("f{i}.deep")
                } else if i % 7 == 0 {
                    "secret".to_string()
                } else {
                    format!("f{i}.txt")
                };
                (name, false)
            })
            .collect();

        let decide = |name: &str, is_dir: bool| snapshot.allows_deletion(Path::new(name), is_dir);

        let serial: Vec<bool> = candidates
            .iter()
            .map(|(name, is_dir)| decide(name, *is_dir))
            .collect();
        let parallel: Vec<bool> = candidates
            .par_iter()
            .map(|(name, is_dir)| decide(name, *is_dir))
            .collect();

        // Decision SET parity: par_iter preserves index order, so the aligned
        // decision vectors must be identical element-for-element.
        assert_eq!(serial, parallel, "parallel decisions diverged from serial");

        // Sanity: the fixture must produce both outcomes, otherwise the parity
        // assertion above could pass vacuously.
        assert!(serial.iter().any(|&d| d), "expected some deletable entries");
        assert!(
            serial.iter().any(|&d| !d),
            "expected some protected entries"
        );
        assert!(!decide("secret", false), "dynamic - secret must protect");
        assert!(!decide("f0.deep", false), "global - *.deep must protect");
        assert!(decide("f1.txt", false), "unmatched entry must be deletable");

        // Emission ORDER parity: the plan emits deletable names name-sorted.
        // Derive that order from both decision vectors; they must match.
        let emission = |decisions: &[bool]| -> Vec<String> {
            let mut names: Vec<String> = candidates
                .iter()
                .zip(decisions)
                .filter(|&(_, &keep)| keep)
                .map(|((name, _), _)| name.clone())
                .collect();
            names.sort_unstable();
            names
        };
        assert_eq!(
            emission(&serial),
            emission(&parallel),
            "parallel emission order diverged from serial"
        );
    }

    #[test]
    fn file_copy_outcome_new_stores_values() {
        let outcome = FileCopyOutcome::new(1000, 0, Some(500));
        assert_eq!(outcome.literal_bytes(), 1000);
        assert_eq!(outcome.compressed_bytes(), Some(500));
    }

    #[test]
    fn file_copy_outcome_new_without_compression() {
        let outcome = FileCopyOutcome::new(2000, 0, None);
        assert_eq!(outcome.literal_bytes(), 2000);
        assert!(outcome.compressed_bytes().is_none());
    }

    #[test]
    fn file_copy_outcome_zero_bytes() {
        let outcome = FileCopyOutcome::new(0, 0, Some(0));
        assert_eq!(outcome.literal_bytes(), 0);
        assert_eq!(outcome.compressed_bytes(), Some(0));
    }

    #[test]
    fn file_copy_outcome_default_is_zero() {
        let outcome = FileCopyOutcome::default();
        assert_eq!(outcome.literal_bytes(), 0);
        assert!(outcome.compressed_bytes().is_none());
    }

    #[test]
    fn file_copy_outcome_clone() {
        let outcome = FileCopyOutcome::new(100, 0, Some(50));
        let cloned = outcome;
        assert_eq!(cloned.literal_bytes(), 100);
        assert_eq!(cloned.compressed_bytes(), Some(50));
    }

    #[test]
    fn file_copy_outcome_debug_format() {
        let outcome = FileCopyOutcome::new(100, 0, None);
        let debug = format!("{outcome:?}");
        assert!(debug.contains("FileCopyOutcome"));
        assert!(debug.contains("100"));
    }

    #[test]
    fn file_copy_outcome_eq() {
        let a = FileCopyOutcome::new(100, 0, Some(50));
        let b = FileCopyOutcome::new(100, 0, Some(50));
        let c = FileCopyOutcome::new(100, 0, Some(60));
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn created_entry_kind_file_debug() {
        let kind = CreatedEntryKind::File;
        let debug = format!("{kind:?}");
        assert!(debug.contains("File"));
    }

    #[test]
    fn created_entry_kind_directory_debug() {
        let kind = CreatedEntryKind::Directory;
        let debug = format!("{kind:?}");
        assert!(debug.contains("Directory"));
    }

    #[test]
    fn created_entry_kind_symlink_debug() {
        let kind = CreatedEntryKind::Symlink;
        let debug = format!("{kind:?}");
        assert!(debug.contains("Symlink"));
    }

    #[test]
    fn created_entry_kind_fifo_debug() {
        let kind = CreatedEntryKind::Fifo;
        let debug = format!("{kind:?}");
        assert!(debug.contains("Fifo"));
    }

    #[test]
    fn created_entry_kind_device_debug() {
        let kind = CreatedEntryKind::Device;
        let debug = format!("{kind:?}");
        assert!(debug.contains("Device"));
    }

    #[test]
    fn created_entry_kind_hard_link_debug() {
        let kind = CreatedEntryKind::HardLink;
        let debug = format!("{kind:?}");
        assert!(debug.contains("HardLink"));
    }

    #[test]
    fn created_entry_kind_clone() {
        let kind = CreatedEntryKind::File;
        let cloned = kind;
        assert!(matches!(cloned, CreatedEntryKind::File));
    }

    #[test]
    fn created_entry_kind_copy() {
        let kind = CreatedEntryKind::Directory;
        let copied = kind;
        // Original still usable after copy
        assert!(matches!(kind, CreatedEntryKind::Directory));
        assert!(matches!(copied, CreatedEntryKind::Directory));
    }

    #[test]
    fn created_entry_debug_contains_path() {
        let entry = CreatedEntry {
            path: PathBuf::from("/test/path"),
            kind: CreatedEntryKind::File,
        };
        let debug = format!("{entry:?}");
        assert!(debug.contains("CreatedEntry"));
        assert!(debug.contains("/test/path"));
        assert!(debug.contains("File"));
    }

    #[test]
    fn created_entry_clone() {
        let entry = CreatedEntry {
            path: PathBuf::from("/some/path"),
            kind: CreatedEntryKind::Symlink,
        };
        let cloned = entry;
        assert_eq!(cloned.path, PathBuf::from("/some/path"));
        assert!(matches!(cloned.kind, CreatedEntryKind::Symlink));
    }

    #[test]
    fn deferred_deletion_creation() {
        let deletion = DeferredDeletion {
            destination: PathBuf::from("/dest"),
            relative: Some(PathBuf::from("rel")),
            keep: vec![OsString::from("file1"), OsString::from("file2")],
            decided: None,
        };
        assert_eq!(deletion.destination, PathBuf::from("/dest"));
        assert_eq!(deletion.relative, Some(PathBuf::from("rel")));
        assert_eq!(deletion.keep.len(), 2);
    }

    #[test]
    fn deferred_deletion_no_relative() {
        let deletion = DeferredDeletion {
            destination: PathBuf::from("/dest"),
            relative: None,
            keep: Vec::new(),
            decided: None,
        };
        assert!(deletion.relative.is_none());
        assert!(deletion.keep.is_empty());
    }

    /// A context recording a protocol-29 batch, positioned on its first file
    /// with the iflags word and sum_head reserved.
    fn batch_file_context(dir: &std::path::Path) -> CopyContext<'static> {
        let config = crate::batch::BatchConfig::new(
            crate::batch::BatchMode::Write,
            dir.join("bf").to_string_lossy().into_owned(),
            29,
        );
        let mut writer = crate::batch::BatchWriter::new(config).expect("batch writer");
        writer
            .write_header(crate::batch::BatchFlags::default())
            .expect("batch header");
        let writer = std::sync::Arc::new(std::sync::Mutex::new(writer));
        let mut context = CopyContext::new(
            LocalCopyExecution::Apply,
            LocalCopyOptions::new().batch_writer(Some(writer)),
            None,
            dir.join("dst"),
        );
        context.batch_flist_index = 1;
        context.batch_entry_index = 0;
        context.begin_batch_file_delta().expect("begin file delta");
        context
    }

    /// While a batch is recorded only a mover that copies the bytes unread is
    /// refused; a clone keeps its shared extents and its one capture read.
    /// With no batch every mover may run.
    #[test]
    fn batch_refuses_only_the_kernel_mover() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recording = batch_file_context(dir.path());
        assert!(!recording.mover_allowed(DataMover::Kernel));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(recording.mover_allowed(DataMover::Clone));

        let plain = CopyContext::new(
            LocalCopyExecution::Apply,
            LocalCopyOptions::new(),
            None,
            dir.path().join("dst"),
        );
        assert!(plain.mover_allowed(DataMover::Kernel));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(plain.mover_allowed(DataMover::Clone));
    }

    /// The batch file checksum of a whole-file run comes from the read that
    /// recorded its tokens: finalizing does not open the source again, so it
    /// succeeds for a source that no longer exists, and the sum is the
    /// protocol's seeded MD4 of the recorded bytes (checksum.c:622-628).
    #[test]
    fn whole_file_batch_sum_comes_from_the_recording_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let gone = dir.path().join("never-created");
        let content: Vec<u8> = (0..70_000u32).map(|i| (i * 7) as u8).collect();
        let mut run = Vec::new();
        for piece in content.chunks(25_600) {
            context
                .record_whole_file_chunk(&mut run, piece, 0, &gone)
                .expect("record chunk");
        }
        context
            .flush_whole_file_run(&mut run, &gone)
            .expect("flush run");
        context
            .finalize_batch_file_delta(&gone)
            .expect("finalize without reopening the source");

        let seed = context
            .options
            .get_batch_writer()
            .expect("batch writer")
            .lock()
            .expect("writer lock")
            .config()
            .checksum_seed;
        let mut md4 = checksums::strong::Md4::new();
        md4.update(&seed.to_le_bytes());
        md4.update(&content);
        let (_, entry) = context.batch_delta_entries.last().expect("file entry");
        assert_eq!(entry[entry.len() - 16..], md4.finalize());
    }

    /// A hard-link group's data built from its source at the last member:
    /// the source the walk listed is recorded whole.
    #[test]
    fn a_listed_source_is_recorded_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let source = dir.path().join("member");
        std::fs::write(&source, b"group data\n").expect("write");
        let listed = std::fs::metadata(&source).expect("stat");
        context
            .record_batch_from_source(&source, &listed)
            .expect("record from source");
        context.flush_batch_delta_to_batch().expect("flush");
        drop(context);
        let batch = std::fs::read(dir.path().join("bf")).expect("read batch");
        assert!(
            batch.windows(11).any(|w| w == b"group data\n"),
            "the record carries the file's bytes"
        );
    }

    /// A source that changed after the walk listed it would give a record
    /// that disagrees with the copy already made from it, so the build fails
    /// as a read error and records nothing.
    ///
    /// upstream: sender.c:801-803 reports `read errors mapping` and
    /// fileio.c:401-408 notes a file that changed mid-transfer.
    #[test]
    fn a_source_changed_since_listing_fails_the_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let source = dir.path().join("member");
        std::fs::write(&source, b"before\n").expect("write");
        let listed = std::fs::metadata(&source).expect("stat");
        std::fs::write(&source, b"after, and longer\n").expect("rewrite");
        let error = context
            .record_batch_from_source(&source, &listed)
            .expect_err("a changed source must not be recorded");
        assert!(error.to_string().contains("read errors mapping"), "{error}");
        assert!(context.batch_delta_entries.is_empty(), "no record written");
    }

    /// A source that vanished after listing fails the same way.
    #[test]
    fn a_vanished_source_fails_the_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let source = dir.path().join("member");
        std::fs::write(&source, b"gone soon\n").expect("write");
        let listed = std::fs::metadata(&source).expect("stat");
        std::fs::remove_file(&source).expect("remove");
        let error = context
            .record_batch_from_source(&source, &listed)
            .expect_err("a vanished source must not be recorded");
        assert_eq!(
            error.kind().as_io().map(|(_, _, io)| io.kind()),
            Some(std::io::ErrorKind::NotFound),
            "{error}"
        );
        assert!(context.batch_delta_entries.is_empty(), "no record written");
    }

    /// A whole-file record of a batch written after the walk is held as its
    /// head only, and its buffer never grows past the slack while the file
    /// is recorded: the tokens are rebuilt at the record's NDX.
    #[test]
    fn a_whole_file_record_is_held_as_its_head() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let source = dir.path().join("big");
        std::fs::write(&source, vec![7u8; 3 << 20]).expect("write");
        context
            .capture_batch_whole_file(&source, 3 << 20)
            .expect("capture");
        let building = context
            .batch_delta_buf
            .as_ref()
            .expect("buffer")
            .get_ref()
            .len();
        assert!(
            building
                <= context.batch_record_head_end() + DEFERRED_TOKEN_SLACK + BATCH_LITERAL_CHUNK + 8,
            "tokens are dropped while recording: {building} bytes"
        );
        context
            .finalize_batch_file_delta(&source)
            .expect("finalize");
        let (idx, entry) = context.batch_delta_entries.last().expect("file entry");
        assert_eq!(
            entry.len(),
            context.batch_record_head_end(),
            "only the head is held"
        );
        assert!(
            context.batch_deferred.contains_key(idx),
            "the record is rebuilt later"
        );
    }

    /// Every whole-file record is held as its head, however small the file:
    /// the bytes held for N records grow by the head size per record, never by
    /// the files' data.
    #[test]
    fn held_bytes_for_many_small_records_do_not_grow_with_their_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let head = context.batch_record_head_end();
        let records = 200;
        for i in 0..records {
            let source = dir.path().join(format!("f{i}"));
            std::fs::write(&source, vec![i as u8; 10_000]).expect("write");
            if i > 0 {
                context.batch_entry_index = i;
                context.begin_batch_file_delta().expect("begin file delta");
            }
            context
                .capture_batch_whole_file(&source, 10_000)
                .expect("capture");
            context
                .finalize_batch_file_delta(&source)
                .expect("finalize");
        }
        let held: usize = context
            .batch_delta_entries
            .iter()
            .map(|(_, data)| data.len())
            .sum();
        assert_eq!(context.batch_delta_entries.len(), records as usize);
        assert_eq!(held, records as usize * head, "only heads are held");
        assert_eq!(context.batch_deferred.len(), records as usize);
    }

    /// A linked member's record is the iflags word, then its group's
    /// transferred member as a vstring: the bytes 3.5.2 writes for
    /// `hf+++++++++ b/x => c/x` (`70` is ITEM_LOCAL_CHANGE|ITEM_IS_NEW|
    /// ITEM_XNAME_FOLLOWS in the high byte).
    #[test]
    fn a_linked_member_record_names_the_transferred_member() {
        use crate::local_copy::batch_order::Follower;
        let created = Follower {
            created: true,
            ..Follower::default()
        };
        // An existing name with a different mtime: ITEM_REPORT_TIME, no IS_NEW.
        let replaced = Follower {
            report: 1 << 3,
            ..Follower::default()
        };
        let uptodate = Follower {
            uptodate: true,
            ..Follower::default()
        };
        assert_eq!(
            hlink_follower_record(&created, b"c/x", false).expect("record"),
            Some(vec![0x00, 0x70, 0x03, b'c', b'/', b'x'])
        );
        // An existing name is replaced, not created: no ITEM_IS_NEW.
        assert_eq!(
            hlink_follower_record(&replaced, b"c/x", false).expect("record"),
            Some(vec![0x08, 0x50, 0x03, b'c', b'/', b'x'])
        );
        // A name already linked to the group carries no name and is written
        // only when something about it changed (generator.c:625-627).
        assert_eq!(
            hlink_follower_record(&uptodate, b"c/x", false).expect("record"),
            None
        );
        // upstream: sender.c:488-490 - the xattr answer follows the name
        // unless want_xattr_optim skips it; the values already went out with
        // the transferred member, so it is the bare end-of-list byte.
        let with_xattr = Follower {
            created: true,
            xattr: true,
            ..Follower::default()
        };
        assert_eq!(
            hlink_follower_record(&with_xattr, b"c/x", false).expect("record"),
            Some(vec![0x00, 0x71, 0x03, b'c', b'/', b'x', 0])
        );
        assert_eq!(
            hlink_follower_record(&with_xattr, b"c/x", true).expect("record"),
            Some(vec![0x00, 0x71, 0x03, b'c', b'/', b'x'])
        );
    }

    /// A delta record cannot be rebuilt once the copy has replaced its basis,
    /// so it is held whole: the residual the deferral does not cover.
    #[test]
    fn a_delta_record_is_held_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let source = dir.path().join("changed");
        std::fs::write(&source, b"delta body\n").expect("write");
        context
            .write_batch_literal_token(b"delta body\n", &source)
            .expect("literal");
        context
            .finalize_batch_file_delta(&source)
            .expect("finalize");
        let (idx, entry) = context.batch_delta_entries.last().expect("file entry");
        assert!(
            entry.len() > context.batch_record_head_end(),
            "tokens are kept"
        );
        assert!(
            !context.batch_deferred.contains_key(idx),
            "nothing to rebuild"
        );
    }

    /// The rebuilt record carries the file's bytes, and the batch matches
    /// what the copy recorded.
    #[test]
    fn a_deferred_record_is_rebuilt_at_flush() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let source = dir.path().join("member");
        let content: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&source, &content).expect("write");
        context
            .capture_batch_whole_file(&source, content.len() as u64)
            .expect("capture");
        context
            .finalize_batch_file_delta(&source)
            .expect("finalize");
        context.flush_batch_delta_to_batch().expect("flush");
        drop(context);
        let batch = std::fs::read(dir.path().join("bf")).expect("read batch");
        assert!(
            batch.windows(4096).any(|w| w == &content[..4096]),
            "the rebuilt tokens carry the source bytes"
        );
    }

    /// A deferred file that changes between the copy and its NDX slot would
    /// give a record that disagrees with the destination, so the flush fails
    /// as a read error.
    ///
    /// upstream: sender.c:801-803 `read errors mapping`; fileio.c:401-408.
    #[test]
    fn a_deferred_file_changed_before_its_slot_fails_the_flush() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut context = batch_file_context(dir.path());
        let source = dir.path().join("member");
        std::fs::write(&source, b"as copied\n").expect("write");
        context
            .capture_batch_whole_file(&source, 10)
            .expect("capture");
        context
            .finalize_batch_file_delta(&source)
            .expect("finalize");
        std::fs::write(&source, b"changed afterwards\n").expect("rewrite");
        let error = context
            .flush_batch_delta_to_batch()
            .expect_err("a changed source must not be rebuilt");
        assert!(error.to_string().contains("read errors mapping"), "{error}");
    }

    /// Runs a local copy of a three-file tree and returns each token stream
    /// it built. `algorithm` is the `-z` codec, `None` without `-z`.
    fn token_streams_built(
        algorithm: Option<CompressionAlgorithm>,
        batch: bool,
        wire_totals: bool,
    ) -> Vec<BuiltTokenStream> {
        token_streams_built_with(algorithm, None, batch, wire_totals)
    }

    /// [`token_streams_built`] with `--compress-threads` set to `threads`.
    fn token_streams_built_with(
        algorithm: Option<CompressionAlgorithm>,
        threads: Option<std::num::NonZeroU8>,
        batch: bool,
        wire_totals: bool,
    ) -> Vec<BuiltTokenStream> {
        let compress = algorithm.is_some();
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).expect("source dir");
        let noise: Vec<u8> = (0..100_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        std::fs::write(source.join("a"), &noise).expect("write a");
        std::fs::write(source.join("b"), "line\n".repeat(20_000)).expect("write b");
        std::fs::write(source.join("c"), b"short").expect("write c");

        let mut options = LocalCopyOptions::new()
            .recursive(true)
            .compress(compress)
            .with_compression_threads(threads);
        if let Some(algorithm) = algorithm {
            options = options.with_compression_algorithm(algorithm);
        }
        if batch {
            let config = crate::batch::BatchConfig::new(
                crate::batch::BatchMode::Write,
                dir.path().join("bf").to_string_lossy().into_owned(),
                32,
            );
            let mut writer = crate::batch::BatchWriter::new(config).expect("batch writer");
            writer
                .write_header(crate::batch::BatchFlags {
                    recurse: true,
                    do_compression: compress,
                    ..Default::default()
                })
                .expect("batch header");
            options =
                options.batch_writer(Some(std::sync::Arc::new(std::sync::Mutex::new(writer))));
        }
        if wire_totals {
            options = options.wire_totals(Some(crate::local_copy::WireTotals::new(
                protocol::ProtocolVersion::NEWEST,
                protocol::CompatibilityFlags::SAFE_FILE_LIST,
            )));
        }
        let mut src = source.into_os_string();
        src.push("/");
        let operands = vec![src, dir.path().join("dst").into_os_string()];
        TokenStream::take_built_on_this_thread();
        crate::local_copy::LocalCopyPlan::from_operands(&operands)
            .expect("plan")
            .execute_with_options(LocalCopyExecution::Apply, options)
            .expect("copy succeeds");
        TokenStream::take_built_on_this_thread()
    }

    /// One `-z` token stream serves every consumer of the compressed size -
    /// the batch file, the `--stats` wire total, the bandwidth limiter and
    /// the per-file count - so the literal data is compressed once per run
    /// whichever of them are active, and a run without `-z` builds none.
    /// upstream: token.c:370 `send_deflated_token()` is the sender's only
    /// encoder; the batch is a tee of its output and `total_written` counts
    /// the same bytes. A batch forces zlib (compat.c:414), so a zstd run
    /// writing a batch builds one zlib stream and no zstd one.
    #[test]
    fn a_run_compresses_through_one_token_stream() {
        let cells = [
            (CompressionAlgorithm::Zlib, true, CompressionAlgorithm::Zlib),
            (
                CompressionAlgorithm::Zlib,
                false,
                CompressionAlgorithm::Zlib,
            ),
            #[cfg(feature = "zstd")]
            (
                CompressionAlgorithm::Zstd,
                false,
                CompressionAlgorithm::Zstd,
            ),
            #[cfg(feature = "zstd")]
            (CompressionAlgorithm::Zstd, true, CompressionAlgorithm::Zlib),
        ];
        for (algorithm, batch, built) in cells {
            for wire_totals in [false, true] {
                assert_eq!(
                    token_streams_built(Some(algorithm), batch, wire_totals),
                    [(built, None)],
                    "-z {algorithm:?} batch={batch} wire_totals={wire_totals}"
                );
            }
        }
        assert!(token_streams_built(None, true, true).is_empty());
    }

    /// `--compress-threads=N` reaches the zstd stream of a local copy as its
    /// `ZSTD_c_nbWorkers` count. upstream: options.c:93
    /// `do_compression_threads`, token.c:752 `ZSTD_c_nbWorkers`.
    #[cfg(feature = "zstd")]
    #[test]
    fn compress_threads_reach_the_zstd_token_stream() {
        let threads = std::num::NonZeroU8::new(2);
        for wire_totals in [false, true] {
            assert_eq!(
                token_streams_built_with(
                    Some(CompressionAlgorithm::Zstd),
                    threads,
                    false,
                    wire_totals
                ),
                [(CompressionAlgorithm::Zstd, threads)],
                "wire_totals={wire_totals}"
            );
        }
    }

    /// `--bwlimit` is charged the bytes of the token stream the run writes -
    /// the deflated data in its token framing - which is also the count
    /// `--stats` reports. It is not charged the length of a separate zlib
    /// stream over the same data, which the local copy used to build only
    /// for the limiter. upstream: io.c:977-980 charges `sleep_for_bwlimit(n)`
    /// with the `n` bytes just written, the output of token.c:370
    /// `send_deflated_token()`.
    #[test]
    fn bandwidth_limiter_is_charged_the_token_stream_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let content = b"Lorem ipsum dolor sit amet, consectetur adipiscing elit.\n".repeat(4096);
        let source = dir.path().join("f");
        std::fs::write(&source, &content).expect("write source");
        let operands = vec![
            source.into_os_string(),
            dir.path().join("g").into_os_string(),
        ];
        let options = LocalCopyOptions::new()
            .compress(true)
            .with_compression_algorithm(CompressionAlgorithm::Zlib)
            .bandwidth_limit(std::num::NonZeroU64::new(1 << 30));
        let options_for_reference = options.clone();

        take_limiter_bytes_charged();
        let summary = crate::local_copy::LocalCopyPlan::from_operands(&operands)
            .expect("plan")
            .execute_with_options(LocalCopyExecution::Apply, options)
            .expect("copy succeeds");
        let charged = take_limiter_bytes_charged();

        let mut reference = TokenStream::from_options(
            &options_for_reference,
            CompressionAlgorithm::Zlib,
            u32::from(protocol::ProtocolVersion::NEWEST.as_u8()),
        )
        .expect("zlib stream");
        reference.reset();
        reference.literal(None, &content).expect("literal");
        reference.finish(None).expect("finish");
        assert_eq!(charged, reference.file_bytes());
        assert_eq!(summary.compressed_bytes(), charged);

        let mut zlib =
            compress::zlib::CountingZlibEncoder::new(compress::zlib::CompressionLevel::Default);
        zlib.write(&content).expect("zlib write");
        assert_ne!(
            charged,
            zlib.finish().expect("zlib finish"),
            "the fixture must tell the token stream from a plain zlib stream"
        );
    }

    /// The local copy builds compressed-token encoders in one place, so a new
    /// consumer of the compressed size has to read the run's one stream rather
    /// than compress the data again.
    #[test]
    fn only_the_token_stream_builds_a_token_encoder() {
        fn visit(dir: &std::path::Path, found: &mut Vec<(std::path::PathBuf, &'static str)>) {
            for entry in std::fs::read_dir(dir).expect("read source dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    visit(&path, found);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).expect("read source");
                    for ctor in ["::new(", "::new_zstd(", "::new_lz4("] {
                        if text.contains(&format!("CompressedTokenEncoder{ctor}")) {
                            found.push((path.clone(), ctor));
                        }
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("local_copy");
        let owner = std::path::Path::new("context_impl").join("token_stream.rs");
        let mut found = Vec::new();
        visit(&root, &mut found);
        found.retain(|(path, _)| !path.ends_with(&owner));
        let found: Vec<String> = found
            .iter()
            .map(|(path, ctor)| format!("{} {ctor}", path.display()))
            .collect();
        assert!(
            found.is_empty(),
            "token encoders built outside TokenStream: {found:?}"
        );
    }

    fn batch_file_bytes(context: &CopyContext<'_>) -> Vec<u8> {
        context
            .batch_delta_buf
            .as_ref()
            .expect("batch delta buffer")
            .get_ref()
            .clone()
    }

    /// generator.c:2424-2429 / sender.c:477-488: a fuzzy basis sets
    /// ITEM_BASIS_TYPE_FOLLOWS and ITEM_XNAME_FOLLOWS, then the type byte and
    /// the vstring name sit between the iflags word and the sum_head.
    #[test]
    fn fuzzy_basis_follows_the_iflags_word() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let mut context = batch_file_context(temp.path());
        context
            .record_batch_basis(protocol::FnameCmpType::Fuzzy(0), b"f.old")
            .expect("record basis");
        let mut expected = (0x8000u16 | 1 << 11 | 1 << 12).to_le_bytes().to_vec();
        expected.extend_from_slice(&[0x83, 5]);
        expected.extend_from_slice(b"f.old");
        expected.extend_from_slice(&protocol::wire::SumHead::WHOLE_FILE.encode());
        assert_eq!(batch_file_bytes(&context), expected);
        assert_eq!(context.batch_delta_sum_head_offset, 2 + 2 + 5);
    }

    /// A partial-dir basis carries the type byte but no name.
    #[test]
    fn partial_dir_basis_carries_only_the_type_byte() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let mut context = batch_file_context(temp.path());
        context
            .record_batch_basis(protocol::FnameCmpType::PartialDir, b"")
            .expect("record basis");
        let mut expected = (0x8000u16 | 1 << 11).to_le_bytes().to_vec();
        expected.push(0x81);
        expected.extend_from_slice(&protocol::wire::SumHead::WHOLE_FILE.encode());
        assert_eq!(batch_file_bytes(&context), expected);
    }

    /// The destination itself is the default basis: nothing follows the word.
    #[test]
    fn destination_basis_leaves_the_row_unchanged() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let mut context = batch_file_context(temp.path());
        let before = batch_file_bytes(&context);
        context
            .record_batch_basis(protocol::FnameCmpType::Fname, b"")
            .expect("record basis");
        assert_eq!(batch_file_bytes(&context), before);
    }
}
