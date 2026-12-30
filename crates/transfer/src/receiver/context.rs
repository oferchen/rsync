//! [`ReceiverContext`] state and the bulk of its method surface.
//!
//! Holds protocol state, the received file list, and the predicates/builders
//! that drive the receive loop. The itemize/info-line emission methods live in
//! the sibling [`super::itemize`] module.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use filters::{FilterChain, FilterSet};
use protocol::flist::{FileEntry, FileListReader};
use protocol::idlist::IdList;
use protocol::stats::DeleteStats;
use protocol::{CompatibilityFlags, NegotiationResult, ProtocolVersion};

use engine::HardlinkApplyTracker;

use crate::config::ServerConfig;
use crate::handshake::HandshakeResult;
use crate::shared::ChecksumFactory;
use crate::transfer_state::TransferPipeline;

use super::file_list::{DirFlist, FileListWindow};
use super::{
    DaemonFilterGate, NDX_CONVERT_CALLS, NDX_CONVERT_CMPS, ParallelThresholds,
    compile_daemon_filter_set, compile_daemon_merge_configs, partition_point_depth,
};

/// Context for the receiver role during a transfer.
///
/// Holds protocol state, configuration, and the file list needed to drive
/// the receive loop. Created via [`ReceiverContext::new`] from a completed
/// [`HandshakeResult`] and [`ServerConfig`], then executed with [`ReceiverContext::run`].
///
/// See the [module-level documentation](crate::receiver) for the full receive workflow.
#[derive(Debug)]
pub struct ReceiverContext {
    /// Negotiated protocol version.
    pub(in crate::receiver) protocol: ProtocolVersion,
    /// Server configuration.
    pub(in crate::receiver) config: ServerConfig,
    /// List of files to receive, addressed by absolute flat index. The
    /// streaming INC_RECURSE receiver releases finished segments from its front.
    pub(in crate::receiver) file_list: FileListWindow,
    /// Negotiated checksum and compression algorithms from Protocol 30+ capability negotiation.
    /// None for protocols < 30 or when negotiation was skipped.
    pub(in crate::receiver) negotiated_algorithms: Option<NegotiationResult>,
    /// Compatibility flags exchanged during protocol setup.
    ///
    /// Controls protocol-specific behaviors like incremental recursion (`INC_RECURSE`),
    /// checksum seed ordering (`CHECKSUM_SEED_FIX`), and file list encoding (`VARINT_FLIST_FLAGS`).
    /// None for protocols < 30 or when compat exchange was skipped.
    pub(in crate::receiver) compat_flags: Option<CompatibilityFlags>,
    /// Checksum seed for XXHash algorithms.
    pub(in crate::receiver) checksum_seed: i32,
    /// Segment boundary table for mapping flat array indices to wire NDX values.
    ///
    /// With INC_RECURSE, each segment has `ndx_start = prev_ndx_start + prev_used + 1`.
    /// Each entry is `(flat_start, ndx_start)`.
    /// Without INC_RECURSE, contains a single entry `(0, 0)`.
    ///
    /// upstream: flist.c:3614 - `flist->ndx_start = prev->ndx_start + prev->used + 1`
    pub(in crate::receiver) ndx_segments: Vec<(usize, i32)>,
    /// Each segment's parent directory as a `dir_flist` index, aligned 1:1
    /// with `ndx_segments` (the generator keeps `segment_parent_flat` the same
    /// way). `None` is upstream's `parent_ndx = -1`: a list with no parent.
    ///
    /// This is the `dir_flist` numbering, NOT a transfer NDX - see
    /// [`DirFlist`]. A sub-list records its header's `dir_ndx`; the first
    /// INC_RECURSE list records `Some(0)` only when rooted at `.`.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:2124-2125`, `flist.c:3468-3469` - `flist->parent_ndx = ndx`.
    /// - `flist.c:3417-3429` - the first list's `-1` rule.
    /// - `generator.c:3317-3338` - the per-directory delete it selects.
    pub(in crate::receiver) segment_parent_dir_ndx: Vec<Option<i32>>,
    /// The file-list `io_error` bits known once each segment was read, aligned
    /// 1:1 with `ndx_segments`. See [`Self::list_io_error_at`].
    pub(in crate::receiver) segment_list_io_error: Vec<i32>,
    /// Flat indexes of the regular files cleared because `--iconv` could not
    /// convert their names. Read only to word a refusal.
    pub(in crate::receiver) unnamed_files: Vec<usize>,
    /// Index into `ndx_segments` of the oldest unreclaimed segment.
    ///
    /// Advances by one each time a completed segment is reclaimed via
    /// `reclaim_oldest_segment()`. Mirrors upstream's `first_flist`
    /// pointer which advances as segments are freed by `flist_free()`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:107` - `first_flist` pointer
    /// - `receiver.c:734` - `flist_free(first_flist)` advances `first_flist`
    pub(in crate::receiver) first_segment_idx: usize,
    /// Lists a `--read-batch` replay that writes nothing has passed: upstream
    /// has freed them, so a later row may not name them (`rsync.c:1059-1068`).
    pub(in crate::receiver) replay_freed_lists: usize,
    /// Lists upstream's generator has been handed in such a replay, and so has
    /// listed under `--list-only` ([`Self::unfinished_listing`]).
    pub(in crate::receiver) replay_listed_lists: usize,
    /// How far such a replay has read the recorded stream.
    pub(in crate::receiver) replay_stage: super::replay_error::ReplayStage,
    /// Count of per-segment `NDX_DONE`s the streaming incremental driver
    /// already emitted mid-walk (RS-3b). The finalize handshake
    /// (`exchange_phase_done`) emits `ndx_segments.len() - segments_released_mid_walk`
    /// so the total per-segment `NDX_DONE` count on the wire is unchanged; it is
    /// 0 on every non-streaming transfer (the live/batch path), which keeps that
    /// finalize byte-identical.
    pub(in crate::receiver) segments_released_mid_walk: usize,
    /// The mid-walk `NDX_DONE`s the sender has not echoed yet, oldest first:
    /// the bytes that its echo of each will prove read.
    ///
    /// The receiver writes the `NDX_DONE` and moves on; the echo is absorbed by
    /// whichever read meets it, which frees the oldest released segment
    /// locally (`receiver.c:923-932`).
    pub(in crate::receiver) segment_echoes_owed: VecDeque<usize>,
    /// Sum of `segment_echoes_owed`.
    pub(in crate::receiver) unechoed_bytes: usize,
    /// Directory entries of segments released from `file_list` mid-walk, with
    /// their flat indices, oldest first.
    ///
    /// Upstream keeps every directory in `dir_flist` after the sub-list that
    /// carried it is freed, because the end-of-walk directory passes still
    /// need them (`touch_up_dirs()`, generator.c:3055-3101). This is the same
    /// O(directories) retention for the entries the streaming receiver
    /// releases; it stays empty on every transfer that releases nothing.
    pub(in crate::receiver) released_dirs: Vec<(usize, FileEntry)>,
    /// Distinct 4 KiB logical blocks written across every received file,
    /// including the phase-2 redo. A server receiver reports it to the client
    /// in `MSG_BLOCK_STATS` at protocol 33+.
    /// upstream: fileio.c:236-261 `stats.touched_blocks_4k`; main.c:1204-1209.
    pub(in crate::receiver) touched_blocks_4k: u64,
    /// The receiver's directory numbering, addressed by the wire `dir_ndx` of an
    /// INC_RECURSE sub-list header (`NDX_FLIST_OFFSET - dir_ndx`).
    ///
    /// A SECOND numbering, independent of the transfer list's NDX. See
    /// [`DirFlist`] for why a cleared duplicate directory must keep its slot:
    /// dropping it shifts every later `dir_ndx` and re-points a hostile sub-list
    /// at a live sibling instead of refusing it.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3339-3345` - the read-loop append that builds it.
    /// - `flist.c:3252-3264` - the bounds and cleared-slot refusals it serves.
    pub(in crate::receiver) dir_flist: DirFlist,
    /// Set of `dir_ndx` values that have already been served a sub-list,
    /// mirroring upstream's per-directory `FLAG_GOT_DIR_FLIST`. A second
    /// sub-list for the same directory is a malicious duplicate and is rejected
    /// fail-closed with `RERR_PROTOCOL`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2955-2960` - `if (file->flags & FLAG_GOT_DIR_FLIST) ...
    ///   "refusing malicious duplicate flist for dir %d" ...
    ///   exit_cleanup(RERR_PROTOCOL)`.
    pub(in crate::receiver) served_dir_flists: HashSet<i32>,
    /// Cached file list reader for compression state continuity across sub-lists.
    ///
    /// Upstream rsync uses `static` variables in `recv_file_entry()` that persist
    /// across `recv_file_list()` calls. This field preserves the same state
    /// (prev_name, prev_mode, prev_uid, prev_gid) between `receive_file_list()`
    /// and `receive_extra_file_lists()`.
    pub(in crate::receiver) flist_reader_cache: Option<FileListReader>,
    /// Requests sent and values received for the shared xattr lists.
    pub(in crate::receiver) xattr_exchange: RefCell<super::xattr_exchange::XattrExchange>,
    /// The ACL cache the appliers read, shared once the initial list is in
    /// and extended from `flist_reader_cache` after every sub-list.
    pub(in crate::receiver) live_acl_cache: Option<crate::disk_commit::LiveAclCache>,
    /// The destination root the transfer entered, set by the pipeline setup and
    /// carried by every [`Self::build_metadata_options`] after it.
    pub(in crate::receiver) destination_root: Option<Arc<metadata::DestinationRoot>>,
    /// UID mappings from remote to local IDs.
    pub(in crate::receiver) uid_list: IdList,
    /// GID mappings from remote to local IDs.
    pub(in crate::receiver) gid_list: IdList,
    /// Compiled daemon-side filter rules from rsyncd.conf module configuration.
    ///
    /// Built from `ServerConfig::daemon_filter_rules` at construction time.
    /// Used to reject daemon-excluded files before accepting transfers and
    /// to prepend server-side rules to the client filter chain for deletion.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:772-779` - `check_filter(&daemon_filter_list, ...)` rejects
    ///   excluded files before accepting transfer data
    /// - `flist.c:513-531` - `path_is_daemon_excluded()` checks each path
    ///   component against the daemon filter list
    pub(in crate::receiver) daemon_filter_set: Option<FilterSet>,
    /// The module's `dir-merge` directives, which [`Self::daemon_filter_set`]
    /// cannot express.
    ///
    /// Held apart because they are read per directory rather than matched
    /// directly: [`Self::daemon_filter_gate`] hands them to a
    /// [`DaemonFilterGate`] for the passes that judge incoming names.
    ///
    /// # Upstream Reference
    ///
    /// - `exclude.c:349-391` - `add_rule()` registers a `FILTRULE_PERDIR_MERGE`
    ///   rule in the global `mergelist_parents` whatever list it belongs to
    /// - `exclude.c:858-925` - `push_local_filters()` fills that mergelist from
    ///   the directory being processed
    pub(in crate::receiver) daemon_merge_configs: Vec<filters::DirMergeConfig>,
    /// The last gate [`Self::daemon_filter_gate`] built, so that the passes
    /// share one reading of the merge files above the destination.
    pub(in crate::receiver) daemon_gate: RefCell<Option<DaemonFilterGate>>,
    /// The deletion rules with those of the merge files above the destination,
    /// once a pass has asked for them.
    pub(in crate::receiver) delete_chain: std::cell::OnceCell<FilterChain>,
    /// Per-directory scoped filter chain for deletion protection.
    ///
    /// Used by `delete_extraneous_files()` to check `allows_deletion()` before
    /// removing destination files not present in the sender's file list. Rules
    /// include global protect/risk rules and per-directory merge file rules.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:delete_in_dir()` - `is_excluded()` check before deletion
    pub(in crate::receiver) filter_chain: FilterChain,
    /// Per-directory merge rules consulted exclusively by the `--delete` pass.
    ///
    /// Held separately from `filter_chain` because `filter_chain` is also read
    /// by the `--prune-empty-dirs` pass (`prune_empty_dirs_pass`); the deletion
    /// pass needs the dir-merge configs (`.rsync-filter`, `.filt`/`.filt2`) so
    /// it can reload each destination directory's per-directory merge files
    /// while scanning, but those rules must not perturb prune-empty-dirs.
    ///
    /// Cloned from `filter_chain` (with `--delete-excluded` folded in) by the
    /// single `compile_receiver_filter_chains` path in `setup_transfer`. On a
    /// daemon/server receiver `filter_chain` is wire-populated; on a
    /// local-client pull the wire filter list is never received
    /// (`should_read_filter_list()` is false in client mode) so it is populated
    /// from the local CLI filter rules instead - either way both chains carry
    /// the same rules.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:delete_in_dir()` -> `change_local_filter_dir()` ->
    ///   `exclude.c:push_local_filters()` reloads dest-side per-dir merge files
    pub(in crate::receiver) deletion_filter_chain: FilterChain,
    /// Tracker for hardlink leader/follower relationships during file apply.
    ///
    /// Records committed leader paths so followers can be hard-linked to them.
    /// Initialized when `--hard-links` is active; `None` otherwise.
    ///
    /// # Upstream Reference
    ///
    /// - `hlink.c:finish_hard_link()` - links deferred followers after leader commit
    /// - `hlink.c:hard_link_check()` - defers follower when leader in-progress
    pub(in crate::receiver) hardlink_tracker: Option<HardlinkApplyTracker>,
    /// Persistent hardlink group state across INC_RECURSE segments.
    ///
    /// Maps gnum (hardlink group number) to whether it has been seen. Populated
    /// during `receive_file_list` and carried across `receive_extra_file_lists`
    /// so that cross-directory hardlink followers are not incorrectly promoted
    /// to leaders when their leader was received in a previous segment.
    ///
    /// # Upstream Reference
    ///
    /// - `hlink.c:match_gnums()` - `prior_hlinks` hashtable persists across segments
    pub(in crate::receiver) prior_hlinks: HashMap<u32, bool>,
    /// Accumulated I/O error flags from the sender's file list for protocol < 30.
    ///
    /// For protocol < 30, the sender writes a 4-byte LE io_error flag after the
    /// id lists (upstream: flist.c:2880-2881). Protocol >= 30 uses MSG_IO_ERROR
    /// or SAFE_FILE_LIST instead.
    pub(in crate::receiver) flist_io_error: i32,
    /// PEER-supplied file-list io_error bits from the protocol < 30 trailer,
    /// sanitized but deliberately NOT gated on `--ignore-errors`.
    ///
    /// Held raw so the gate is applied in exactly one place -
    /// [`Self::flist_reader_io_error`] - identically to the protocol >= 30
    /// trailer the file-list reader accumulates.
    pub(in crate::receiver) peer_flist_io_error: i32,
    /// Shared handle on the raw wire byte counter, used to measure the
    /// file-list spans for `stats.flist_size`.
    ///
    /// Upstream snapshots `stats.total_read` (the raw descriptor counter,
    /// io.c:887) at `recv_file_list()` entry and accumulates the delta on
    /// return (flist.c:2943, flist.c:3135), so the figure counts raw wire
    /// bytes - multiplex frame headers included - not decoded entry bytes.
    /// This handle is the same counter that feeds `bytes_received`.
    pub(in crate::receiver) raw_read_counter: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// Bytes written for the sender that it has made no room for yet.
    unsent_output: Arc<std::sync::atomic::AtomicUsize>,
    /// Marked when a pulling client reaches upstream's receiver/generator
    /// fork (main.c:1141); `None` when no caller asked for it.
    fork_point: Option<Arc<crate::ForkPoint>>,
    /// Accumulated `File list size` in raw wire bytes across every received
    /// file-list span (initial list plus INC_RECURSE sub-list segments).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3135` - `stats.flist_size += stats.total_read - start_read;`
    pub(in crate::receiver) flist_size: u64,
    /// Number of file-list entries received, initial list and INC_RECURSE
    /// sub-lists alike - the `--stats` "Number of files" total.
    ///
    /// Bumped with [`Self::received_type_counts`], so it survives segment
    /// reclaim and never depends on which entries are still resident.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3438` - `stats.num_files += flist->used` at the end of every
    ///   `recv_file_list()` call.
    pub(in crate::receiver) received_files_total: usize,
    /// Per-type tallies `(dirs, symlinks, devices, specials)` of every
    /// received file-list entry, initial list and INC_RECURSE sub-lists alike.
    ///
    /// Bumped as each entry is read, before `flist_sort_and_clean()` can
    /// tombstone a duplicate or a pruned directory, and left untouched when a
    /// completed segment is later reclaimed - so the `--stats` breakdown never
    /// depends on which entries are still resident.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3339-3352` - `recv_file_list()` bumps `stats.num_dirs` /
    ///   `num_symlinks` / `num_devices` / `num_specials` in its read loop.
    pub(in crate::receiver) received_type_counts: (u64, u64, u64, u64),
    /// Sum of `F_LENGTH` over every received regular file and symlink, bumped
    /// at the same point as [`Self::received_type_counts`].
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1639-1640` - `recv_file_entry()` adds `file_length` to
    ///   `stats.total_size` when `S_ISREG(mode) || S_ISLNK(mode)`.
    pub(in crate::receiver) received_total_size: u64,
    /// Byte totals the remote sender transmitted in its `handle_stats()` trailer,
    /// captured by `finalize_transfer` on a client pull.
    ///
    /// Upstream's client receiver reports the sender's cached raw descriptor
    /// counters, swapping their meaning (main.c:391-398): the sender's total_read
    /// becomes "Total bytes sent" and its total_written becomes "Total bytes
    /// received". `None` until the trailer is read (e.g. an empty file list never
    /// sends one), and always `None` on a server receiver, which upstream never
    /// has read the trailer at all.
    pub(in crate::receiver) sender_stats: Option<crate::receiver::stats::SenderStats>,
    /// Per-operation thresholds for switching between sequential and parallel execution.
    ///
    /// Different operations have different overhead profiles: CPU-bound signature
    /// computation benefits from parallelism at lower counts than I/O-bound stat calls.
    pub(in crate::receiver) parallel_thresholds: ParallelThresholds,
    /// Deletion stats produced by the receiver's pre-transfer `--delete` sweep.
    ///
    /// Populated by `delete_extraneous_files` from both `run_pipelined` and
    /// `run_pipelined_incremental`, then consumed by `exchange_phase_done` to
    /// emit `NDX_DEL_STATS` at the phase boundary. Mirrors upstream's
    /// daemon-recv fork where the generator (which performs the delete pass)
    /// is also the side that emits `write_del_stats(f_out)`.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3411-3415` - early `write_del_stats` when `delete_mode || force_delete || read_batch`
    /// - `generator.c:3461-3465` - late `write_del_stats` for delete-delay / delete-after
    /// - `main.c:251-264` - `write_del_stats()` wire format
    pub(in crate::receiver) pending_del_stats: DeleteStats,
    /// Deletions performed to make room for a replacement entry, rather than by
    /// the `--delete` sweep.
    ///
    /// Upstream has no second counter: `delete_dir_contents()` strips
    /// `DEL_MAKE_ROOM` before recursing, so the entries inside a cleared
    /// directory obstacle bump the same `stats.deleted_*` globals as a
    /// delete-pass victim (only the obstacle node itself stays uncounted). The
    /// obstacle sites run behind `&self`, so the tally is accumulated in a
    /// `Cell` - the same shape `created_stats` uses - and folded into
    /// `pending_del_stats` wherever the receiver reports its deletions.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:186-187` - `DEL_MAKE_ROOM` stripped for the recursion
    /// - `delete.c:350-365` - `log_delete()` / `stats.deleted_*` skipped only for `DEL_MAKE_ROOM`
    pub(in crate::receiver) make_room_delete_stats: std::cell::Cell<DeleteStats>,
    /// Transfer pipeline FSM tracking the current protocol phase.
    ///
    /// Enforces the linear phase progression through the transfer lifecycle.
    /// Initialized at `FilterExchange` by `run_server_with_handshake` and
    /// advanced through `FileListTransfer`, `DeltaTransfer`, `Finalization`,
    /// and `Complete` as the receiver progresses.
    pub(in crate::receiver) pipeline: TransferPipeline,
    /// Whether `setup_transfer`'s pre-flight mkdir actually created the
    /// destination root directory this run.
    ///
    /// Mirrors upstream `main.c:856-863` which sets `FLAG_DIR_CREATED` on the
    /// first flist entry only when the receiver had to `do_mkdir()` the dest
    /// root. The generator's `itemize()` then ORs `ITEM_IS_NEW` for the root
    /// entry, emitting `cd+++++++++ ./`. When the dest root already existed
    /// (e.g. `up1/ -> up2/` where `up2` is present), the flag stays clear and
    /// the root reports a metadata-only row that the standard significance
    /// gate drops. `emit_itemize` reads this to decide whether to force the
    /// created-directory glyph for the root entry.
    pub(in crate::receiver) dest_root: super::dest_root::DestRoot,
    /// Flat indices of entries whose missing parent the directory pass must
    /// decide (see `abort_on_entry_without_parent`), in list order.
    pub(in crate::receiver) orphan_entries: Vec<usize>,
    /// Whether the sender has finished transmitting the file list.
    ///
    /// Set to `true` once `receive_file_list` completes on a non-INC_RECURSE
    /// transfer (the whole list arrives in one shot), or once the terminating
    /// `NDX_FLIST_EOF` marker is read during INC_RECURSE sub-list reception.
    /// The lazy segment-fetch primitives in [`super::file_list`] consult this to
    /// know when no further segments can arrive, so they never block on a wire
    /// read past the end of the list.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:107` / `io.c:1900-1936` - `flist_eof` gates the generator's
    ///   on-demand `recv_file_list()` fetch loop.
    pub(in crate::receiver) flist_eof: bool,
    /// When set, itemize rows are buffered (keyed by flist index) instead of
    /// written to the client sink at their emit site, then drained once in
    /// flist-index order by [`Self::flush_itemize_rows`] just before
    /// finalization. This reproduces upstream's single flist-index-order walk
    /// (`generator.c:3340-3355` -> `recv_generator` -> `itemize`), where a
    /// directory row immediately precedes its children, rather than oc's
    /// two-phase "all dirs, then all files" emission order.
    ///
    /// Defaults to `false`: every non-deferred caller emits immediately, exactly
    /// as before. Only [`Self::run_pipelined`] opts in; the sync, incremental,
    /// and async receive paths are converted separately.
    pub(in crate::receiver) defer_itemize: bool,
    /// Set while the file list is walked one sub-list at a time. The walk then
    /// releases finished lists and itemizes hard-link followers itself; the
    /// shared pipeline loop leaves both alone.
    pub(in crate::receiver) streams_lists: bool,
    /// Buffer of rendered itemize rows keyed by flist index, drained in ascending
    /// key order by [`Self::flush_itemize_rows`]. Populated only while
    /// [`Self::defer_itemize`] is set. A `Vec` per index tolerates the phase-2
    /// redo re-itemizing an entry. `RefCell` suffices: every emit site runs on
    /// the main driver thread (rayon workers never touch this).
    pub(in crate::receiver) itemize_rows: RefCell<BTreeMap<usize, Vec<String>>>,
    /// `--list-only` rows with the flat index of their entry, collected per
    /// sub-list and drained by [`Self::publish_list_only_entries`]. The index is
    /// kept because entries that are not listed leave gaps.
    pub(in crate::receiver) list_only_rows: Vec<(usize, super::ListOnlyEntry)>,
    /// Metadata-bearing itemize rows keyed by flist index, collected instead of
    /// [`Self::itemize_rows`] when a custom `--out-format` is active on a pulling
    /// client (`info_flags.out_format_active` and `client_mode`). Drained in
    /// ascending key order after the transfer by the SSH/daemon driver, which
    /// hands each row to the client `ItemizeCallback` so the CLI renders the
    /// user's template - the receiver's own stdout string path is suppressed in
    /// this mode. Upstream renders `--out-format` inline via `log_item`; oc-rsync
    /// routes the raw fields to the CLI's out-format layer to preserve crate
    /// layering (`cli -> core -> transfer`).
    pub(in crate::receiver) event_rows:
        RefCell<BTreeMap<usize, Vec<crate::progress::OwnedItemizeRow>>>,
    /// When set, plain `-v` (name-only, no `-i`) client-mode file names are
    /// emitted in flist-index order as each file is reached in the transfer
    /// loop - interleaved with `--progress` - instead of being buffered in the
    /// logging event queue and rendered as a block at end of run. This restores
    /// upstream's `log_before_transfer` behaviour (`receiver.c:1102-1106`, name
    /// printed per file just before its data). Only [`Self::run_pipelined`]
    /// opts in; `-i`/`-vi` itemize output is unaffected and still flows through
    /// [`Self::itemize_rows`].
    pub(in crate::receiver) interleave_names: bool,
    /// Directory (and other pre-transfer) `-v` name lines buffered under their
    /// flist index while [`Self::interleave_names`] is set, released in
    /// ascending index order just before each child file is reached (and any
    /// trailing entries flushed at end) so a directory name precedes its
    /// children exactly as upstream's single flist-order walk emits them.
    pub(in crate::receiver) name_rows: RefCell<BTreeMap<usize, Vec<String>>>,
    /// True when a live `--progress` renderer is active on the client. The
    /// renderer already prints each transferred file's name before its bar, so
    /// while it runs the receiver only releases buffered directory names in
    /// order (the renderer never sees directory entries) and leaves the file
    /// names to it, avoiding a duplicate name per file.
    pub(in crate::receiver) progress_active: bool,
    /// Count of server-mode hardlink-follower itemize records emitted this phase
    /// that the peer's sender will echo back (upstream `sender.c:300-306` echoes
    /// every non-transfer item). The pipeline response loop is request-count
    /// driven and never reads these echoes, so they must be drained at the phase
    /// boundary - after the receiver's NDX_DONE unblocks the sender to flush -
    /// before [`Self::read_expected_ndx_done`] expects the sender's NDX_DONE.
    /// `Cell` because the emit site runs behind a `&self` pipeline closure.
    pub(in crate::receiver) hardlink_follower_echoes: std::cell::Cell<usize>,
    /// Rows of a dry run whose echoes are still to be read, after the
    /// `NDX_DONE` that ends the rows (see `EchoPacing`).
    pub(in crate::receiver) dry_run_echoes: usize,
    /// The hard-link followers whose destination name was found missing when
    /// their itemize record was decided. The link pass links those without
    /// stat'ing the name a second time; a link that fails anyway takes the
    /// checked path.
    pub(in crate::receiver) hardlink_free_names: RefCell<crate::receiver::itemize::FlatIndexSet>,
    /// The entries this run produced or verified: the quick check matched,
    /// the transfer committed, or an alternate directory supplied the file.
    /// A hard-link group links to such a member only.
    pub(in crate::receiver) hardlink_verified: RefCell<crate::receiver::itemize::FlatIndexSet>,
    /// The hard-linked entries the generator skipped, which the link pass
    /// leaves as they are. upstream: hlink.c:623 `FLAG_SKIP_HLINK`.
    pub(in crate::receiver) hardlink_skipped: RefCell<crate::receiver::itemize::FlatIndexSet>,
    /// The hard-link groups whose first member was skipped, by group number.
    pub(in crate::receiver) hardlink_virtual_first:
        RefCell<std::collections::HashMap<u32, crate::receiver::itemize::VirtualFirst>>,
    /// The hard-link leaders seen so far, extended as file-list segments
    /// arrive. `RefCell` because the follower records are written behind
    /// `&self`.
    pub(in crate::receiver) hardlink_leader_index:
        RefCell<crate::receiver::itemize::HardlinkLeaderIndex>,
    /// Sender `NDX_DONE`s already consumed by a response read, each the
    /// sender's phase boundary arriving while a request was unanswered.
    ///
    /// Upstream counts phases purely from the sender's `NDX_DONE`s
    /// (receiver.c:917-950), so each one counts against the next
    /// [`Self::read_expected_ndx_done`] instead of being read again. `Cell`
    /// for the same `&self` reason as `hardlink_follower_echoes`.
    pub(in crate::receiver) early_sender_ndx_dones: std::cell::Cell<usize>,
    /// Phase-ending generator writes (`NDX_DONE`, `NDX_DEL_STATS`) already
    /// sent, so none is written twice.
    ///
    /// upstream: generator.c:3368-3416 writes them as soon as the receiver
    /// has finished the previous phase, before the replies to the requests
    /// that precede them are read.
    pub(in crate::receiver) phase_end_writes_sent: std::cell::Cell<usize>,
    /// The generator's keepalive counters; see `receiver::loopchk`.
    pub(in crate::receiver) loopchk: std::cell::Cell<super::loopchk::LoopChk>,
    /// Sender phase `NDX_DONE`s read so far; each lets the generator's next
    /// phase-ending writes go out.
    pub(in crate::receiver) sender_phase_dones: std::cell::Cell<usize>,
    /// Sender `NDX_DONE`s consumed so far. Under INC_RECURSE each one frees
    /// the oldest received flist, so once the count reaches
    /// `ndx_segments.len()` every list is gone - upstream's `first_flist ==
    /// NULL` - and a further sub-list marker is refused. `Cell` because the
    /// phase-boundary reads hold `&self`.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:923-932` - `flist_free(first_flist)` per `NDX_DONE`.
    /// - `flist.c:3240-3251` - the refusal once `first_flist` is NULL.
    pub(in crate::receiver) sender_ndx_dones: std::cell::Cell<usize>,
    /// Metadata-only itemize records a server-mode receiver must forward over
    /// the wire, as `(flist index, wire iflags)` in flist order.
    ///
    /// A quick-check-matched file whose attributes still differ produces no
    /// transfer request, but upstream's generator writes `NDX +
    /// write_shortint(iflags)` for it anyway (generator.c:671-682) so the
    /// pushing client's sender can print the `.f...p.....`-style row
    /// (sender.c:306-307 `maybe_log_item`). The candidate scan records those
    /// rows here and the transfer loop interleaves them with the file requests
    /// in flist-index order, consuming the sender's per-record echo
    /// (sender.c:483-500 `write_ndx_and_attrs`) inline. Empty on a pull: a
    /// client-mode receiver prints its rows locally instead.
    ///
    /// upstream: generator.c:665-676 - `itemize()` wire emission gate.
    pub(in crate::receiver) no_transfer_itemize: RefCell<Vec<(usize, u16)>>,
    /// Directory itemize rows a server receiver under INC_RECURSE holds back
    /// until the directory's own sub-list is walked, keyed by the directory's
    /// name, as `(flist index, iflags, entry)`. The entry is kept with the row
    /// because the segment that listed the directory may be released first;
    /// upstream likewise keeps directories in `dir_flist`'s pool
    /// (flist.c:1397-1402).
    ///
    /// upstream: generator.c:1997-1999 - a directory met inside its parent's
    /// list is `is_dir < 0`, so recv_generator() only creates it there
    /// (generator.c:2253-2270); generate_files() itemizes it when its sub-list
    /// becomes `cur_flist` (generator.c:3317-3324).
    pub(in crate::receiver) deferred_dir_rows:
        RefCell<HashMap<std::path::PathBuf, (usize, u32, FileEntry)>>,
    /// Released sub-list heads by flist index, as `(flat start of the
    /// sub-list, gap NDX, entry)`. The row sorts ahead of that sub-list's
    /// entries and goes out on the gap NDX `ndx_start - 1` (generator.c:3324).
    pub(in crate::receiver) released_dir_heads: RefCell<HashMap<usize, (usize, i32, FileEntry)>>,
    /// True when this server receiver must write per-file lines to a daemon
    /// module's log file (`transfer logging = yes`). Set by
    /// [`Self::enable_daemon_log`] before the transfer runs. Independent of the
    /// client's `-i`: upstream's daemon receiver logs every processed entry via
    /// `maybe_log_item()`/`log_item(FLOG)` regardless of what the client requested
    /// (`receiver.c:870,993,1424`).
    pub(in crate::receiver) daemon_log_active: bool,
    /// Whether the module's `log format` contains a `%i` escape (upstream
    /// `logfile_format_has_i`, `clientserver.c:866`). Gates whether non-transfer
    /// items (dirs, up-to-date files) are logged; transferred files are always
    /// logged.
    pub(in crate::receiver) daemon_logfile_format_has_i: bool,
    /// Per-file daemon-log rows collected during the transfer, keyed by flist
    /// index. Receive passes record them out of flist order (directory
    /// creation, candidate selection, hard-link followers, commits), so they
    /// are written in flist order once every entry is processed, which is the
    /// order upstream's receiver logs them as it reads each index.
    pub(in crate::receiver) daemon_log_rows: RefCell<crate::progress::DaemonLogRows>,
    /// The daemon's module log, set for every daemon receiver with a log sink
    /// whether or not the module has `transfer logging` (upstream log.c:588
    /// logs on `am_daemon` alone). Diagnostics and `del.` rows are written
    /// through it as they are raised.
    pub(in crate::receiver) daemon_log_sink: Option<crate::progress::SharedDaemonLog>,
    /// The destination directory relative to the daemon module root, which
    /// `%f` joins in front of every logged name (upstream's receiver
    /// `curr_dir + module_dirlen`, log.c `case 'f'`). Empty at the root.
    pub(in crate::receiver) daemon_log_dir: std::path::PathBuf,
    /// The destination directory in the form that opens files and in the
    /// user's spelling; `None` until get_local_name() has settled it.
    pub(in crate::receiver) literal_dest: Option<fast_io::LiteralRoot>,
    /// The lone entry's file-list name when the single-file rename wrote it
    /// under another name. The daemon log and the `skipping non-regular file`
    /// line show the file-list name (upstream's `log_item()` renders
    /// `f_name(file)`, never `local_name`; generator.c:2555-2556 swaps
    /// `fname` for `f_name(file, NULL)` under `solo_file`).
    pub(in crate::receiver) single_file_renamed_from: Option<std::path::PathBuf>,
    /// The last whole-file sum read from the sender, which `%C` shows for a
    /// transfer (upstream's `sender_file_sum` global, receiver.c:722).
    pub(in crate::receiver) sender_file_sum:
        std::cell::Cell<[u8; crate::progress::MAX_FILE_SUM_LEN]>,
    /// `%b` for the transfer about to be logged: payload read for the file.
    pub(in crate::receiver) daemon_log_data_read: std::cell::Cell<u64>,
    /// Per-type tally of entries this receiver created (destination absent
    /// before the transfer), keyed by `ITEM_IS_NEW`. Reconstructs the
    /// `--stats` "Number of created files" breakdown locally, exactly as
    /// upstream's receiver does - the counts never cross the wire. Bumped at
    /// each new-entry site (directory, symlink, device/FIFO, regular file, and
    /// new hardlink followers) via [`Self::record_created`], then folded into
    /// the returned `TransferStats`. `Cell` because most creation sites run
    /// behind a `&self` receiver method.
    ///
    /// upstream: receiver.c:796-809 - `stats.created_*++` under `ITEM_IS_NEW`.
    pub(in crate::receiver) created_stats: std::cell::Cell<protocol::stats::CreatedStats>,
    /// Upstream's `got_xfer_error` as set by this receiver's *own*
    /// `FERROR_XFER` diagnostics, as opposed to the ones read off the wire.
    ///
    /// A daemon module's filter rules are enforced here, so a refused push is
    /// reported by the receiver rather than by the peer; upstream still sets
    /// `got_xfer_error` locally at the `rwrite()` call (before the `am_server`
    /// branch), which is what lifts the run to `RERR_PARTIAL`. Folded into
    /// `TransferStats::got_xfer_error` alongside the wire-side count. `Cell`
    /// because the emit sites run behind a `&self` receiver method.
    ///
    /// upstream: log.c:586-587 - `case FERROR_XFER: got_xfer_error = 1;`.
    pub(in crate::receiver) got_xfer_error: std::cell::Cell<bool>,
    /// Extraneous-entry victims decided during the transfer walk for a
    /// `--delete-delay` run, awaiting execution after the transfer completes.
    ///
    /// Populated by [`collect_delayed_deletions`] at the early (pre-loop) delete
    /// site and drained by [`execute_delayed_deletions`] at the late site, so the
    /// deletion *decision* uses the DURING-time destination state while the
    /// physical unlink is postponed to the end of the run. Empty for every other
    /// delete mode.
    ///
    /// upstream: generator.c:221 `remember_delete()` fills the delete-delay buffer
    /// during the walk; generator.c:3443 `do_delayed_deletions()` flushes it after
    /// `generate_files()` finishes.
    ///
    /// [`collect_delayed_deletions`]: Self::collect_delayed_deletions
    /// [`execute_delayed_deletions`]: Self::execute_delayed_deletions
    pub(in crate::receiver) delayed_delete_victims:
        Vec<crate::receiver::directory::deletion::DeletedEntry>,
    /// Listing failures met below a remembered directory while a
    /// `--delete-delay` plan was recorded. Upstream lists such a directory only
    /// when the replay deletes it, so these are reported, and raise the I/O
    /// error, at replay time.
    ///
    /// upstream: generator.c:317-339 do_delayed_deletions() -> delete_item()
    /// -> delete.c:delete_dir_contents() -> flist.c:2453-2462.
    pub(in crate::receiver) delayed_delete_notices:
        std::cell::RefCell<Vec<crate::receiver::directory::delete_failure::DeleteNotice>>,
    /// The candidates a `--delete-delay` run remembered while `--max-delete`
    /// or `--one-file-system` routes deletion through the serial executor,
    /// awaiting `execute_remembered_deletions` after the transfer.
    ///
    /// A `RefCell` because the delete scan runs behind `&self`.
    ///
    /// upstream: generator.c:412-414 - `delete_during == 2` remembers a
    /// candidate whatever else is set; delete.c:307 applies the cap and
    /// delete.c:206 the mount check when `do_delayed_deletions()` replays it.
    pub(in crate::receiver) delayed_capped_deletions:
        std::cell::RefCell<Vec<crate::receiver::directory::deletion::RememberedDir>>,
    /// The filesystems a `--one-file-system` delete pass has opened so far,
    /// kept for the run because INC_RECURSE deletes one directory per call.
    /// `None` until the first directory is reached.
    #[cfg(unix)]
    pub(in crate::receiver) delete_devices:
        std::cell::RefCell<Option<engine::delete::DeleteDevices>>,
    /// Where the `--one-file-system` device changes in the file list, for the
    /// drivers that hold the whole list. See `whole_list_devices`.
    #[cfg(unix)]
    pub(in crate::receiver) delete_device_changes:
        std::cell::OnceCell<Vec<(std::path::PathBuf, u64)>>,
    /// Directories this run created before its delete pass, which the
    /// `--one-file-system` rule does not judge by their own device (see
    /// [`note_created_dir`](Self::note_created_dir)).
    #[cfg(unix)]
    pub(in crate::receiver) created_dirs:
        std::cell::RefCell<std::collections::HashSet<std::path::PathBuf>>,
    /// Devices the delete pass sees at and below each destination path, in
    /// place of a real mount.
    #[cfg(all(unix, test))]
    pub(in crate::receiver) mounted_devices: std::collections::HashMap<std::path::PathBuf, u64>,
    /// An inode and the device the delete pass sees on it, whatever path led to
    /// it. Comes before `mounted_devices`.
    #[cfg(all(unix, test))]
    pub(in crate::receiver) mounted_inode: Option<(u64, u64)>,
    /// Guards the one-shot "IO error encountered -- skipping file deletion"
    /// notice so the whole delete pass is skipped exactly once when the sender's
    /// file list was built after a general I/O error and `--ignore-errors` was
    /// not given. Mirrors upstream's static `already_warned` in
    /// `delete_in_dir()`; skipping protects destination files that merely never
    /// made it into an incomplete file list from being unlinked as extraneous.
    ///
    /// upstream: generator.c:365-372 - `delete_in_dir()` returns early (printing
    /// once) whenever `io_error & IOERR_GENERAL && !ignore_errors`.
    pub(in crate::receiver) io_error_delete_warning_emitted: std::cell::Cell<bool>,
    /// `io_error` bits the delete pass raised itself (a directory it could not
    /// list), which stop later deletions just as a sender-side error does.
    ///
    /// upstream: flist.c:2461 - `send_directory()` sets the global `io_error`
    /// that generator.c:365 `delete_in_dir()` checks.
    pub(in crate::receiver) delete_io_error: std::cell::Cell<i32>,
    /// Deletions `--max-delete` refused anywhere in the run - every delete sweep
    /// and every directory emptied to make room - reported once at the end of
    /// the generator by `finish_delete_limit`.
    ///
    /// A `Cell` because the make-room sites run behind `&self`.
    ///
    /// upstream: delete.c:36 `skipped_deletes` - one run-wide counter, bumped at
    /// delete.c:307-308 and reported at generator.c:3454-3459.
    pub(in crate::receiver) skipped_deletes: std::cell::Cell<u64>,
    /// True when this receiver is applying a recorded batch (`--read-batch`)
    /// rather than talking to a live peer. Mirrors upstream's `read_batch`
    /// global as seen by the receiving client: the batch file is fed straight
    /// in as `f_in` and the generator's `f_out` has no live consumer
    /// (`main.c:670-686`). The flag gates the `!read_batch` decisions the
    /// receive path shares with the network path - today only keeping the
    /// batch `f_in` unmultiplexed (`main.c:1499-1506`). Always `false` on every
    /// network transfer, so the wire path is byte-identical; set only by
    /// [`run_local_replay`](Self::run_local_replay).
    pub(in crate::receiver) local_replay: bool,
    /// The session's delta-token decoder, created by the first transfer pass
    /// and handed to every later one.
    ///
    /// The sender keeps one compressor for the whole run and only flushes it
    /// between files, so its zstd stream spans every file list and the phase-2
    /// redo. A pass that built its own decoder would read the continuation of
    /// that stream without a frame header. upstream: token.c:837-866
    /// recv_zstd_token() creates `zstd_dctx` once (`decomp_init_done`).
    pub(in crate::receiver) session_token_reader: Option<crate::token_reader::TokenReader>,
    /// Directories raised to owner-`rwx` for the transfer whose strict
    /// `dest_mode()` result must be reinstated by `touch_up_dirs`, as
    /// `(path, strict permission bits)`.
    ///
    /// Only the `!preserve_perms` arm records here: upstream rewrites
    /// `file->mode = dest_mode(...)` in place (generator.c:2292) so its
    /// `touch_up_dirs` can read the collapsed mode straight off the flist,
    /// while oc's flist keeps the sender's original mode - for a pre-existing
    /// directory the collapsed mode (the destination's own pre-transfer bits,
    /// rsync.c:475-485) is recoverable ONLY at first-visit time, so it is
    /// recorded then. The `--perms` restore continues to read the flist
    /// directly. Guarded by a `Mutex` because directory metadata application
    /// may run from the parallel batch path.
    ///
    /// upstream: generator.c:2341-2350 raise + generator.c:3084 fix_dir_perms.
    #[cfg(unix)]
    pub(in crate::receiver) dir_perm_restores: std::sync::Mutex<Vec<(std::path::PathBuf, u32)>>,
    /// Whether this session has made its `--backup-dir`, shared by the
    /// replace, delete and commit backup paths.
    ///
    /// upstream: rsync 3.5.3 backup.c `backup_name()` static `initialized`.
    pub(in crate::receiver) backup_dir_cache: std::sync::Arc<engine::BackupDirCache>,
}

impl ReceiverContext {
    /// Whether the generator leaves `entry` alone because it is a parent the
    /// sender flagged as implied and `--no-implied-dirs` is in force: it is
    /// neither created nor listed, named or re-timed, and an existing
    /// destination entry of that name - a symlink included - is not replaced.
    ///
    /// oc keeps upstream's `FLAG_IMPLIED_DIR` as a directory that is a top
    /// directory without content (`XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR`).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1503-1504` - `XMIT_TOP_DIR` with `XMIT_NO_CONTENT_DIR` sets
    ///   `FLAG_IMPLIED_DIR`
    /// - `generator.c:2018`, `generator.c:2238`, `generator.c:3076` -
    ///   `!implied_dirs && file->flags & FLAG_IMPLIED_DIR` skips the entry in
    ///   the list-only, generate and touch-up passes
    pub(in crate::receiver) fn skips_implied_dir(&self, entry: &FileEntry) -> bool {
        self.config.flags.no_implied_dirs
            && entry.is_dir()
            && entry.top_dir()
            && !entry.content_dir()
    }

    /// `path`, below the destination, as the user spelled the destination.
    pub(crate) fn shown<'p>(
        &self,
        path: &'p std::path::Path,
    ) -> std::borrow::Cow<'p, std::path::Path> {
        match &self.literal_dest {
            Some(dest) => dest.shown(path),
            None => fast_io::plain_path(path),
        }
    }

    /// Renders a flist-relative name the way upstream's `full_fname()` does on
    /// the receiver, whose `curr_dir` is the destination root.
    ///
    /// `dest_root` of `None` falls back to the process working directory.
    pub(crate) fn full_fname(
        &self,
        relative: &std::path::Path,
        dest_root: Option<&std::path::Path>,
    ) -> String {
        use crate::full_fname::{FullFnamePaths, full_fname_path};
        let connection = &self.config.connection;
        let paths = match (
            connection.daemon_module.as_deref(),
            connection.served_root.as_ref(),
            dest_root,
        ) {
            (Some(module), Some(served), dest) => {
                FullFnamePaths::daemon(module, served, dest.unwrap_or(served.path()))
            }
            (_, _, Some(dest)) => FullFnamePaths::rooted_at(dest),
            _ => FullFnamePaths::non_daemon(),
        };
        full_fname_path(relative, paths)
    }

    /// How `full_fname()` names a received entry, whose name is relative to
    /// `dest_dir`, or to the starting directory while that is `None`.
    pub(in crate::receiver) fn wire_names(
        &self,
        dest_dir: Option<&std::path::Path>,
    ) -> protocol::iconv::FullFname {
        use crate::full_fname::FullFnamePaths;
        let connection = &self.config.connection;
        let module = connection.daemon_module.as_deref();
        match (module, connection.served_root.as_ref(), dest_dir) {
            (Some(_), served @ Some(_), dest) => FullFnamePaths::receiver(module, served, dest),
            (_, _, Some(dest)) => {
                // upstream: util1.c:1604 - change_dir() cleans `curr_dir`.
                let dest = FullFnamePaths::non_daemon().curr_dir.join(dest);
                let dest = filters::collapse_dot_dot_dirs(&dest);
                return FullFnamePaths::rooted_at(&dest).wire_names();
            }
            _ => FullFnamePaths::non_daemon(),
        }
        .wire_names()
    }

    /// Creates a new receiver context from a completed handshake and server config.
    ///
    /// Initializes protocol state, INC_RECURSE NDX offset, and empty file list.
    /// Compiles daemon filter rules from `ServerConfig::daemon_filter_rules` into
    /// a `FilterSet` for per-file exclusion checking during transfer.
    /// Execute the transfer via [`run`](Self::run).
    ///
    /// The `pipeline` parameter carries the transfer FSM state from the
    /// orchestration layer. It should be at `FilterExchange` when the
    /// receiver is created.
    #[must_use]
    pub fn new(
        handshake: &HandshakeResult,
        config: ServerConfig,
        pipeline: TransferPipeline,
    ) -> Self {
        // upstream: flist.c:3304 - ndx_start = inc_recurse ? 1 : 0
        let inc_recurse = handshake
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::INC_RECURSE));
        let initial_ndx_start = i32::from(inc_recurse);

        // upstream: compat.c:661-663 - legacy (protocol < 30) peers verify the
        // append prefix, so promote plain `--append` to `--append-verify`.
        let mut config = config;
        config.promote_append_mode_for_protocol(handshake.protocol);

        let hardlink_tracker = if config.flags.hard_links {
            Some(HardlinkApplyTracker::new())
        } else {
            None
        };

        // upstream: clientserver.c:916-935 - daemon_filter_list is built from
        // module filter/exclude/include directives and used by all roles.
        let daemon_filter_set = compile_daemon_filter_set(&config.daemon_filter_rules);
        let daemon_merge_configs = compile_daemon_merge_configs(&config.daemon_filter_rules);

        Self {
            protocol: handshake.protocol,
            config,
            file_list: FileListWindow::default(),
            negotiated_algorithms: handshake.negotiated_algorithms,
            compat_flags: handshake.compat_flags,
            checksum_seed: handshake.checksum_seed,
            ndx_segments: vec![(0, initial_ndx_start)],
            segment_parent_dir_ndx: vec![None],
            segment_list_io_error: vec![0],
            unnamed_files: Vec::new(),
            first_segment_idx: 0,
            replay_freed_lists: 0,
            replay_listed_lists: 0,
            replay_stage: super::replay_error::ReplayStage::default(),
            segments_released_mid_walk: 0,
            segment_echoes_owed: VecDeque::new(),
            unechoed_bytes: 0,
            touched_blocks_4k: 0,
            released_dirs: Vec::new(),
            dir_flist: DirFlist::default(),
            served_dir_flists: HashSet::new(),
            flist_reader_cache: None,
            xattr_exchange: RefCell::default(),
            live_acl_cache: None,
            destination_root: None,
            uid_list: IdList::new(),
            gid_list: IdList::new(),
            daemon_filter_set,
            daemon_merge_configs,
            daemon_gate: RefCell::default(),
            delete_chain: std::cell::OnceCell::new(),
            filter_chain: FilterChain::empty(),
            deletion_filter_chain: FilterChain::empty(),
            hardlink_tracker,
            prior_hlinks: HashMap::new(),
            flist_io_error: 0,
            peer_flist_io_error: 0,
            raw_read_counter: None,
            unsent_output: Arc::default(),
            fork_point: None,
            flist_size: 0,
            received_files_total: 0,
            received_type_counts: (0, 0, 0, 0),
            received_total_size: 0,
            sender_stats: None,
            parallel_thresholds: ParallelThresholds::default(),
            pending_del_stats: DeleteStats::new(),
            make_room_delete_stats: std::cell::Cell::new(DeleteStats::new()),
            pipeline,
            dest_root: super::dest_root::DestRoot::Present,
            orphan_entries: Vec::new(),
            flist_eof: false,
            defer_itemize: false,
            streams_lists: false,
            itemize_rows: RefCell::new(BTreeMap::new()),
            list_only_rows: Vec::new(),
            event_rows: RefCell::new(BTreeMap::new()),
            interleave_names: false,
            name_rows: RefCell::new(BTreeMap::new()),
            progress_active: false,
            hardlink_follower_echoes: std::cell::Cell::new(0),
            dry_run_echoes: 0,
            hardlink_free_names: RefCell::default(),
            hardlink_verified: RefCell::default(),
            hardlink_skipped: RefCell::default(),
            hardlink_virtual_first: RefCell::default(),
            hardlink_leader_index: RefCell::default(),
            early_sender_ndx_dones: std::cell::Cell::new(0),
            phase_end_writes_sent: std::cell::Cell::new(0),
            loopchk: std::cell::Cell::default(),
            sender_phase_dones: std::cell::Cell::new(0),
            sender_ndx_dones: std::cell::Cell::new(0),
            no_transfer_itemize: RefCell::new(Vec::new()),
            deferred_dir_rows: RefCell::new(HashMap::new()),
            released_dir_heads: RefCell::new(HashMap::new()),
            daemon_log_active: false,
            daemon_logfile_format_has_i: false,
            daemon_log_rows: RefCell::new(BTreeMap::new()),
            daemon_log_sink: None,
            daemon_log_dir: std::path::PathBuf::new(),
            literal_dest: None,
            single_file_renamed_from: None,
            sender_file_sum: std::cell::Cell::new([0; crate::progress::MAX_FILE_SUM_LEN]),
            daemon_log_data_read: std::cell::Cell::new(0),
            created_stats: std::cell::Cell::new(protocol::stats::CreatedStats::new()),
            got_xfer_error: std::cell::Cell::new(false),
            delayed_delete_victims: Vec::new(),
            delayed_delete_notices: std::cell::RefCell::new(Vec::new()),
            delayed_capped_deletions: std::cell::RefCell::new(Vec::new()),
            #[cfg(unix)]
            delete_devices: std::cell::RefCell::new(None),
            #[cfg(unix)]
            delete_device_changes: std::cell::OnceCell::new(),
            #[cfg(unix)]
            created_dirs: std::cell::RefCell::new(std::collections::HashSet::new()),
            #[cfg(all(unix, test))]
            mounted_devices: std::collections::HashMap::new(),
            #[cfg(all(unix, test))]
            mounted_inode: None,
            io_error_delete_warning_emitted: std::cell::Cell::new(false),
            delete_io_error: std::cell::Cell::new(0),
            skipped_deletes: std::cell::Cell::new(0),
            // upstream: read_batch defaults off; the network path never sets it.
            local_replay: false,
            session_token_reader: None,
            #[cfg(unix)]
            dir_perm_restores: std::sync::Mutex::new(Vec::new()),
            backup_dir_cache: std::sync::Arc::default(),
        }
    }

    /// Builds a receiver context primed to replay a recorded batch file,
    /// seeding its negotiated protocol state from the batch header instead of a
    /// live handshake.
    ///
    /// Upstream's `--read-batch` never negotiates with a peer: `setup_protocol()`
    /// reads the recorded protocol version, compat flags, and checksum seed back
    /// from the batch fd - the same three values `start_write_batch()` teed at
    /// capture - and pins them for the whole replay. This constructor mirrors
    /// that by translating the already-parsed `BatchHeader`
    /// into the negotiated state [`new`](Self::new) expects, reusing the batch
    /// reader's single header parse as the one source of truth.
    ///
    /// The returned context drives via
    /// [`run_local_replay`](Self::run_local_replay): its basis/signature
    /// computation reuses the batch's `checksum_seed`, its file-list decode uses
    /// the pinned protocol and compat flags, and nothing is negotiated on any
    /// wire.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidData`](std::io::ErrorKind::InvalidData)
    /// when the header carries a protocol version outside the supported range,
    /// or an FSM error if the initial pipeline transition is rejected.
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c:612,776` - under `read_batch`, `setup_protocol()` reads
    ///   `remote_protocol` and `compat_flags` from the batch fd rather than
    ///   exchanging them with a peer.
    /// - `io.c:2694-2697` - `start_write_batch()` wrote those same values
    ///   (protocol, compat varint for proto >= 30, checksum seed) into the
    ///   header at capture.
    pub fn for_batch_replay(
        header: &engine::batch::BatchHeader,
        config: ServerConfig,
    ) -> std::io::Result<Self> {
        // upstream: compat.c:610 remote_protocol = read_int(f_in) - the batch
        // pins the protocol it was recorded under; reject anything the wire
        // types cannot represent or the negotiator does not support.
        let protocol = u8::try_from(header.protocol_version)
            .ok()
            .and_then(|raw| ProtocolVersion::try_from(raw).ok())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "batch header carries unsupported protocol version {}",
                        header.protocol_version
                    ),
                )
            })?;

        // upstream: compat.c:765 compat_flags = read_varint(f_in) - recorded
        // only for protocol >= 30, which is exactly when the header carries the
        // varint (io.c:2695-2696). `None` below 30 leaves compat state absent,
        // matching a legacy negotiation.
        let compat_flags = header
            .compat_flags
            .map(|bits| CompatibilityFlags::from_bits(bits as u32));

        let handshake = HandshakeResult {
            protocol,
            buffered: Vec::new(),
            // The batch already carries the recorded compat exchange; replay
            // exchanges nothing.
            compat_exchanged: true,
            client_args: None,
            io_timeout: None,
            // Algorithm negotiation is a live-peer exchange with no recorded
            // form; the seed alone pins the checksum family
            // (get_checksum_algorithm falls back to the protocol default).
            negotiated_algorithms: None,
            compat_flags,
            // upstream: io.c:2697 write_int(batch_fd, checksum_seed) - the seed
            // the basis/signature checksums must reuse on replay.
            checksum_seed: header.checksum_seed,
        };

        // Mirror the network receiver's FSM position at construction: the
        // handshake is complete, so advance to FilterExchange (lib.rs:713-716).
        let mut pipeline = TransferPipeline::new(crate::role::ServerRole::Receiver);
        pipeline
            .advance_to(crate::transfer_state::TransferPhase::FilterExchange)
            .map_err(crate::fsm_error)?;

        Ok(Self::new(&handshake, config, pipeline))
    }

    /// Creates a receiver context for unit testing with a default pipeline.
    ///
    /// The pipeline is initialized at `FilterExchange`, matching the state
    /// when a real `run_server_with_handshake` dispatches to the receiver.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_for_test(handshake: &HandshakeResult, config: ServerConfig) -> Self {
        let mut pipeline = TransferPipeline::new(crate::role::ServerRole::Receiver);
        pipeline
            .advance_to(crate::transfer_state::TransferPhase::FilterExchange)
            .expect("test pipeline advance");
        Self::new(handshake, config, pipeline)
    }

    /// Installs `entries` as the receiver's initial file-list segment.
    ///
    /// `file_list` is `pub(in crate::receiver)`, so the transfer-phase drivers
    /// that consume this context as a [`FlistMarkerSink`](super::ndx_stream::FlistMarkerSink)
    /// cannot build one from their own test modules. Exposed at crate scope so
    /// they can, without widening the field itself.
    #[cfg(test)]
    pub(crate) fn set_file_list_for_test(&mut self, entries: Vec<FileEntry>) {
        self.file_list = entries.into();
    }

    /// Advances the pipeline FSM to `DeltaTransfer` for tests that need to
    /// exercise [`finalize_transfer`](Self::finalize_transfer) directly.
    ///
    /// Walks the FSM through `FileListTransfer -> DeltaTransfer` so the
    /// caller can drop straight into the post-transfer finalization sequence
    /// without having to run a real file-list or delta exchange.
    #[cfg(test)]
    pub(in crate::receiver) fn advance_pipeline_to_delta_transfer_for_test(&mut self) {
        self.pipeline
            .advance_to(crate::transfer_state::TransferPhase::FileListTransfer)
            .expect("test pipeline advance to FileListTransfer");
        self.pipeline
            .advance_to(crate::transfer_state::TransferPhase::DeltaTransfer)
            .expect("test pipeline advance to DeltaTransfer");
    }

    /// Attaches the raw wire byte counter used to measure file-list spans.
    ///
    /// The counter must be the raw transport counter that also feeds
    /// `bytes_received` (upstream `stats.total_read`, io.c:887). Must be set
    /// before [`run`](Self::run) for `File list size` to be reported.
    pub fn set_raw_read_counter(&mut self, counter: Arc<std::sync::atomic::AtomicU64>) {
        self.raw_read_counter = Some(counter);
    }

    /// Attaches the count of written bytes that the sender has made no room for
    /// yet, which the connection keeps up to date.
    pub fn set_unsent_output(&mut self, unsent: Arc<std::sync::atomic::AtomicUsize>) {
        self.unsent_output = unsent;
    }

    /// Whether so much output waits for room that no further request may join it
    /// while another one is unanswered.
    ///
    /// upstream: io.c io_start_buffering_out() - the output buffer holds 64 KiB,
    /// and the generator waits in perform_io() when it is full.
    pub(in crate::receiver) fn output_is_full(&self) -> bool {
        self.unsent_output
            .load(std::sync::atomic::Ordering::Relaxed)
            >= protocol::iobuf::OUT_BUFFER_SIZE
    }

    /// Attaches the marker the receiver sets when it reaches the point where
    /// an upstream pull client forks into receiver and generator.
    pub fn set_fork_point(&mut self, point: Arc<crate::ForkPoint>) {
        self.fork_point = Some(point);
    }

    /// Marks upstream's receiver/generator fork, carrying the raw read count
    /// both halves inherit.
    ///
    /// upstream: main.c:1141 `do_recv()` forks once the file list is in and
    /// `get_local_name()` has prepared the destination (main.c:1561-1563).
    pub(in crate::receiver) fn mark_fork(&self) {
        if let Some(point) = &self.fork_point {
            point.mark(self.flist_span_start());
        }
    }

    /// The fork marker, when a caller asked for one.
    pub(in crate::receiver) fn fork_point(&self) -> Option<&Arc<crate::ForkPoint>> {
        self.fork_point.as_ref()
    }

    /// Counts the notice upstream's receiver sends its generator once a
    /// file's data is in.
    ///
    /// upstream: receiver.c:1501-1509 - `send_msg_success()` when
    /// `remove_source_files || inc_recurse || F_IS_HLINKED(file)`, unless
    /// `--delay-updates` defers the file (`recv_ok == 2`). A failed
    /// verification sends `MSG_REDO` or `MSG_NO_SEND` in its place
    /// (receiver.c:1534-1547), the same 8 bytes, which the model does not
    /// tell apart.
    pub(in crate::receiver) fn note_generator_notice(&self, entry: &protocol::flist::FileEntry) {
        let Some(point) = &self.fork_point else {
            return;
        };
        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE));
        if !self.config.write.delay_updates
            && (inc_recurse || self.config.flags.remove_source_files || entry.hlinked())
        {
            point.send_int_message();
        }
    }

    /// Returns the accumulated `File list size` in raw wire bytes.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3135` - `stats.flist_size += stats.total_read - start_read;`
    #[must_use]
    pub fn flist_size(&self) -> u64 {
        self.flist_size
    }

    /// Returns the byte totals the sender transmitted in its `handle_stats()`
    /// trailer, or `None` when no trailer was read (empty file list, or a server
    /// receiver that never reads one).
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:391-398` - client receiver reads the sender's cached counters.
    #[must_use]
    pub fn sender_stats(&self) -> Option<&crate::receiver::stats::SenderStats> {
        self.sender_stats.as_ref()
    }

    /// Snapshots the raw read counter at the start of a file-list span.
    ///
    /// upstream: flist.c:3233 `start_read = stats.total_read;`
    pub(in crate::receiver) fn flist_span_start(&self) -> u64 {
        self.raw_read_counter
            .as_ref()
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    /// Accumulates the raw bytes read since `start` into `flist_size`.
    ///
    /// upstream: flist.c:3437 `stats.flist_size += stats.total_read - start_read;`
    pub(in crate::receiver) fn flist_span_end(&mut self, start: u64) {
        if let Some(counter) = &self.raw_read_counter {
            self.flist_size = self
                .flist_size
                .saturating_add(counter.load(Ordering::Relaxed).saturating_sub(start));
        }
    }

    /// Converts a wire NDX value to a flat file list array index.
    ///
    /// Inverse of [`Self::flat_to_wire_ndx`]. Walks the segment table
    /// (`ndx_segments`) to find the segment owning `wire_ndx` and
    /// computes the flat offset within it. Returns `None` when the wire
    /// NDX falls outside every segment's range (for example NDX 0 under
    /// INC_RECURSE, which is reserved).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3277` - segment table layout used to do the inverse
    ///   mapping.
    pub(in crate::receiver) fn wire_to_flat_ndx(&self, wire_ndx: i32) -> Option<usize> {
        let segments = &self.ndx_segments;
        // Find the segment whose `ndx_start` is <= wire_ndx.
        let seg_idx = segments
            .partition_point(|&(_, ns)| ns <= wire_ndx)
            .checked_sub(1)?;
        let (flat_start, ndx_start) = segments[seg_idx];
        if wire_ndx < ndx_start {
            return None;
        }
        let offset = (wire_ndx - ndx_start) as usize;
        let flat_idx = flat_start + offset;
        // Bound by the next segment's flat_start (or file_list len for
        // the last segment), so we never return an index past the end
        // of the segment we located.
        let seg_end = segments
            .get(seg_idx + 1)
            .map_or(self.file_list.len(), |&(start, _)| start);
        if flat_idx >= seg_end {
            return None;
        }
        Some(flat_idx)
    }

    /// Converts a flat file list array index to a wire NDX value.
    ///
    /// Updates the [`NDX_CONVERT_CALLS`] / [`NDX_CONVERT_CMPS`] counters used
    /// for INC_RECURSE diagnostic I4 (#2199).
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3349` - `ndx = i + cur_flist->ndx_start`
    pub(in crate::receiver) fn flat_to_wire_ndx(&self, flat_idx: usize) -> i32 {
        let segments = &self.ndx_segments;
        NDX_CONVERT_CALLS.fetch_add(1, Ordering::Relaxed);
        NDX_CONVERT_CMPS.fetch_add(partition_point_depth(segments.len()), Ordering::Relaxed);
        let seg_idx = segments.partition_point(|&(start, _)| start <= flat_idx) - 1;
        let (flat_start, ndx_start) = segments[seg_idx];
        ndx_start + (flat_idx - flat_start) as i32
    }

    /// Returns the negotiated protocol version.
    #[must_use]
    pub const fn protocol(&self) -> ProtocolVersion {
        self.protocol
    }

    /// Returns a reference to the server configuration.
    #[must_use]
    pub const fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Returns the file-list checksum algorithm based on negotiation and protocol.
    ///
    /// upstream: checksum.c - `file_sum_nni` selects algorithm for file checksums
    #[must_use]
    pub(in crate::receiver) const fn get_checksum_algorithm(&self) -> protocol::ChecksumAlgorithm {
        if let Some(negotiated) = &self.negotiated_algorithms {
            negotiated.checksum
        } else if self.protocol.uses_varint_encoding() {
            protocol::ChecksumAlgorithm::MD5
        } else {
            protocol::ChecksumAlgorithm::MD4
        }
    }

    /// Returns the negotiated compatibility flags.
    ///
    /// Returns `None` for protocols < 30 or when compat exchange was skipped.
    /// The flags control protocol-specific behaviors like incremental recursion,
    /// checksum seed ordering, and file list encoding.
    pub const fn compat_flags(&self) -> Option<protocol::CompatibilityFlags> {
        self.compat_flags
    }

    /// Returns the resident part of the received file list.
    ///
    /// Every entry is resident unless the streaming INC_RECURSE receiver has
    /// released finished segments, in which case the slice starts at the
    /// oldest live entry.
    #[must_use]
    pub fn file_list(&self) -> &[FileEntry] {
        self.file_list.live()
    }

    /// Creates a configured `FileListReader` matching the current protocol and flags.
    pub(in crate::receiver) fn build_flist_reader(&self) -> FileListReader {
        let mut reader = if let Some(flags) = self.compat_flags {
            FileListReader::with_compat_flags(self.protocol, flags)
        } else {
            FileListReader::new(self.protocol)
        }
        .with_preserve_uid(self.config.flags.owner)
        .with_preserve_gid(self.config.flags.group)
        .with_preserve_links(self.config.flags.links)
        .with_preserve_devices(self.config.flags.devices)
        .with_preserve_specials(self.config.flags.specials)
        .with_preserve_hard_links(self.config.flags.hard_links)
        .with_preserve_acls(self.config.flags.acls)
        .with_preserve_xattrs(self.config.flags.xattrs)
        // upstream: xattrs.c:898 - receive_xattr() keeps rsync.%FOO only at
        // preserve_xattrs >= 2, so the level has to reach the reader.
        .with_xattr_level(u32::from(self.config.flags.xattrs_level))
        // upstream: xattrs.c:879-887 - receive_xattr() keeps a non-user.*
        // name verbatim when `am_root > 0`, stores it disguised under
        // `--fake-super` (`am_root < 0`) and drops it when `am_root == 0`.
        .with_am_root(self.config.am_root())
        .with_preserve_atimes(self.config.flags.atimes)
        // upstream: flist.c:1218-1222 - `recv_file_entry()` reads the crtime
        // varlong whenever `crtimes_ndx` is set and XMIT_CRTIME_EQ_MTIME is
        // clear, exactly as it reads the atime above. Without this the receiver
        // desynchronises from the sender's file list the moment a file's birth
        // time differs from its mtime: the crtime bytes get parsed as the mode
        // field and the transfer dies with "received file entry with
        // zero-length filename". The generator side already sets it
        // (generator/context.rs:467).
        .with_preserve_crtimes(self.config.flags.crtimes)
        .with_delete_missing_args(self.config.file_selection.delete_missing_args)
        .with_relative_paths(self.config.flags.relative)
        // upstream: flist.c:1509 - below protocol 30 the deletion scope of the
        // received directories depends on `recurse`.
        .with_recurse(self.config.flags.recursive)
        .with_sanitize_paths(self.config.sanitize_paths);

        // upstream: flist.c - always_checksum includes per-file checksums in the file list
        if self.config.flags.checksum {
            let factory = ChecksumFactory::from_negotiation(
                self.negotiated_algorithms.as_ref(),
                self.protocol,
                self.checksum_seed,
                self.compat_flags.as_ref(),
            );
            reader = reader.with_always_checksum(factory.digest_length());
        }

        if let Some(ref converter) = self.config.connection.iconv {
            // upstream: flist.c:1404 gates recv-side symlink-target conversion on
            // `sender_symlink_iconv` (compat.c:801-803). Only transcode targets
            // when the peer negotiated CF_SYMLINK_ICONV; otherwise the target
            // arrives as raw local bytes and must pass through untouched.
            let symlink_iconv = self
                .compat_flags
                .is_some_and(|f| f.contains(protocol::CompatibilityFlags::SYMLINK_ICONV));
            reader = reader
                .with_iconv(converter.clone())
                .with_symlink_iconv(symlink_iconv);
            reader.set_full_fname(self.wire_names(None));
        }

        reader
    }

    /// Returns true when iconv is active, indicating the receiver must keep
    /// its NDX-addressed file list in sender wire-emit order rather than
    /// re-sorting on local-charset bytes.
    ///
    /// Mirrors upstream's `need_unsorted_flist = 1` flag, which `options.c`
    /// sets whenever a non-`"-"` `iconv_opt` is present - with NO check for
    /// whether the two encodings actually differ. The wire NDX addresses the
    /// unsorted `flist->files[]` array on BOTH peers, so a peer that keeps its
    /// list unsorted (any upstream with `--iconv`, identity spec included)
    /// requires this side to do the same, or the NDX the generator sends
    /// resolves to a different entry on the sender (e.g. a directory ->
    /// "received request to transfer non-regular file"). An identity converter
    /// (same local/remote encoding) is NOT exempt: upstream still sets the flag
    /// for `--iconv=UTF-8,UTF-8`, so mirroring the byte-for-byte behaviour
    /// requires suppressing the reorder whenever a converter is configured.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2516-2521` - `need_unsorted_flist = 1` for any `iconv_opt`
    ///   except the client-side `"-"`, with no same-encoding short-circuit.
    /// - `flist.c:2859-2872` - under `need_unsorted_flist`, `flist->files[]`
    ///   stays in scan order and only a separate `flist->sorted[]` pointer
    ///   array is sorted; "both sides will use the unsorted index number for
    ///   each item".
    pub(in crate::receiver) fn iconv_reorder_suppressed(&self) -> bool {
        self.config.connection.needs_unsorted_flist()
    }

    /// Resolves the xattr list for a file entry from the cached `FileListReader`.
    ///
    /// Returns `None` if xattrs are not being preserved, if the file entry has no
    /// xattr index, or if the cache lookup fails. The returned `XattrList` is
    /// cloned from the cache for use by the disk commit thread.
    ///
    /// # Upstream Reference
    ///
    /// Mirrors `xattrs.c:set_xattr()` which looks up `F_XATTR(file)` in the
    /// global xattr list cache `rsync_xal_l`.
    /// File-list `io_error` bits, with upstream's rule applied exactly once.
    ///
    /// Upstream keeps two rules apart and this is the only place oc expresses
    /// them:
    ///
    /// * a PEER-supplied trailer value is accumulated only when
    ///   `--ignore-errors` is absent - `flist.c:3295`, `:3615` and `:3718` all
    ///   read `if (!ignore_errors) io_error |= err & IOERR_VALID_MASK`;
    /// * a locally-generated decode error is accumulated unconditionally -
    ///   `flist.c:1087`'s filename-transcode failure has no `ignore_errors`
    ///   check anywhere on the receiver side.
    ///
    /// Both protocol eras feed the same expression: the protocol >= 30 trailer
    /// via [`FileListReader::peer_io_error`], the protocol < 30 trailer via
    /// `peer_flist_io_error`. Holding the peer value raw and gating here is what
    /// keeps the rule in one place - five call sites previously drained a single
    /// combined getter and four of them applied the wrong rule.
    pub(in crate::receiver) fn flist_reader_io_error(&self) -> i32 {
        let reader = self.flist_reader_cache.as_ref();
        let peer = self.peer_flist_io_error
            | reader.map_or(0, protocol::flist::FileListReader::peer_io_error);
        let local = reader.map_or(0, protocol::flist::FileListReader::local_io_error);
        protocol::combine_flist_io_error(peer, local, self.config.deletion.ignore_errors)
    }

    /// File-list `io_error` bits that count when segment `segment_idx` is
    /// walked: those of the lists up to and including it.
    ///
    /// A read for another purpose can take in sub-lists that are walked much
    /// later. Upstream's generator reads the next list only after it finished
    /// the current one, so an error in a later list's trailer does not stop
    /// the deletions of an earlier directory. With `--hard-links` upstream
    /// reads lists ahead, so every list received so far counts. The same holds
    /// for a segment without a recorded value: too many errors keep a file, too
    /// few would delete one.
    ///
    /// upstream: generator.c:3309-3315 (the `--hard-links` lookahead),
    /// generator.c:3376-3377 `wait_for_receiver()`, flist.c:3282-3303.
    pub(in crate::receiver) fn list_io_error_at(&self, segment_idx: usize) -> i32 {
        match self.segment_list_io_error.get(segment_idx) {
            Some(&known) if !self.config.flags.hard_links => known,
            _ => self.flist_reader_io_error(),
        }
    }

    /// The sender's xattr list for `entry`, brought up to what earlier
    /// entries sharing it have already requested and received.
    pub(crate) fn resolve_xattr_list(
        &self,
        entry: &protocol::flist::FileEntry,
    ) -> Option<protocol::xattr::XattrList> {
        if !self.config.flags.xattrs {
            return None;
        }
        let ndx = entry.xattr_ndx()? as usize;
        let reader = self.flist_reader_cache.as_ref()?;
        let mut list = reader.xattr_cache().get(ndx).cloned()?;
        self.xattr_exchange.borrow().settle(ndx, &mut list);
        Some(list)
    }

    /// Keeps the xattr values the sender delivered for `entry`, for it and
    /// for every later entry that shares its list.
    ///
    /// upstream: xattrs.c:782-797 recv_xattr_request()
    pub(crate) fn record_xattr_values(&self, entry: &FileEntry, values: &[(i32, Vec<u8>)]) {
        if values.is_empty() {
            return;
        }
        if let Some(ndx) = entry.xattr_ndx() {
            self.xattr_exchange
                .borrow_mut()
                .store_values(ndx as usize, values);
        }
    }

    /// Returns the `x`-modifier xattr-name filter to screen received xattrs
    /// when applying them, or `None` when the transfer carries no such rules.
    ///
    /// The returned set is consulted via [`FilterSet::xattr_name_allowed`] at
    /// each xattr apply site so an excluded name is neither written to nor
    /// removed from the destination.
    ///
    /// # Upstream Reference
    ///
    /// Mirrors upstream's `saw_xattr_filter` gate: `receive_xattr()`
    /// (xattrs.c:871) and `rsync_xal_set()` (xattrs.c:1104) both consult
    /// `name_is_excluded(name, NAME_IS_XATTR, ALL_FILTERS)`.
    pub(in crate::receiver) fn xattr_name_filter(&self) -> Option<&FilterSet> {
        let global = self.filter_chain.global();
        global.has_xattr_rules().then_some(global)
    }

    /// Owned (`Arc`) form of [`xattr_name_filter`](Self::xattr_name_filter) for
    /// apply sites that run on the disk-commit thread or in a parallel map and
    /// therefore cannot borrow `self`.
    pub(in crate::receiver) fn xattr_name_filter_arc(&self) -> Option<Arc<FilterSet>> {
        self.xattr_name_filter().map(|set| Arc::new(set.clone()))
    }

    /// Determines if input multiplex should be activated based on mode and protocol.
    ///
    /// The activation threshold differs by mode:
    ///
    /// **Client mode** (daemon pull - `main.c:1482-1483` `client_run !am_sender`):
    /// - `if (protocol_version >= 23) io_start_multiplex_in(f_in);`
    ///
    /// **Server mode** (daemon/SSH receiver - `main.c:1313-1314` `do_recv`):
    /// - `if (protocol_version >= 30) io_start_multiplex_in(f_in);`
    /// - Protocol < 30 uses `io_start_buffering_in()` instead (no multiplex).
    ///
    /// **Local replay** (`--read-batch`): never. Upstream gates every
    /// `io_start_multiplex_in(f_in)` on `!read_batch` (`main.c:1499-1506`),
    /// because the batch file is a raw, one-way recorded stream that was never
    /// framed. [`local_replay`](Self::local_replay) mirrors that gate so a
    /// batch-fed `f_in` stays in `Plain` (undemuxed) mode.
    #[must_use]
    pub(crate) const fn should_activate_input_multiplex(&self) -> bool {
        if self.local_replay {
            // upstream: main.c:1537 `if (!read_batch)` - the recorded batch
            // stream is never multiplexed, so keep the reader Plain.
            return false;
        }
        if self.config.connection.client_mode {
            // Client mode: >= 23 (upstream main.c:1482-1483)
            self.protocol.supports_multiplex_io()
        } else {
            // Server mode: >= 30 (upstream main.c:1295-1296)
            self.protocol.uses_binary_negotiation()
        }
    }

    /// The end of the connection this receiver's reader serves.
    ///
    /// Every server receiver (rsh `--server` or daemon) forwards a peer's
    /// `MSG_INFO`/`MSG_ERROR` rather than rendering it: upstream's receiver
    /// child sets `send_msgs_to_gen = am_server` and passes the frame to its
    /// generator, whose `rwrite()` frames it to the client (and a daemon's
    /// also logs it). A client receiver renders it locally.
    ///
    /// upstream: main.c:1158, log.c:568-577 (forward), log.c:588-635
    #[must_use]
    pub(crate) fn reader_role(&self) -> crate::reader::LocalRole {
        crate::reader::LocalRole::from_client_mode(self.config.connection.client_mode)
    }

    /// Determines if filter list should be read from sender.
    ///
    /// For a daemon receiver, the filter list is only read when
    /// `--prune-empty-dirs` is active, or `--delete` is active and either
    /// `--delete-excluded` is off or the negotiated protocol is >= 29. This
    /// mirrors upstream `recv_filter_list()`'s `receiver_wants_list` and must
    /// stay in lockstep with the sender's `send_filter_list()` gate so both ends
    /// agree on whether a list crosses the wire.
    ///
    /// In client mode, skip reading because the client already sent filters to the daemon.
    ///
    /// # Upstream Reference
    ///
    /// `exclude.c:1995-1996` -
    /// `receiver_wants_list = prune_empty_dirs || (delete_mode && (!delete_excluded || protocol_version >= 29))`
    #[must_use]
    pub(in crate::receiver) const fn should_read_filter_list(&self) -> bool {
        let receiver_wants_list = crate::receiver_wants_filter_list(
            self.config.flags.prune_empty_dirs,
            self.config.flags.delete,
            self.config.deletion.delete_excluded,
            self.protocol,
        );
        !self.config.connection.client_mode && receiver_wants_list
    }

    /// Sets the per-directory filter chain for deletion filtering.
    ///
    /// Called after receiving the filter list from the sender, before the
    /// deletion pass. The chain is used by `delete_extraneous_files()`.
    pub fn set_filter_chain(&mut self, chain: FilterChain) {
        self.filter_chain = chain;
    }

    /// Returns a reference to the per-directory filter chain.
    #[must_use]
    pub fn filter_chain(&self) -> &FilterChain {
        &self.filter_chain
    }

    /// Returns the compiled daemon filter set, if any rules were configured.
    ///
    /// Used by `build_files_to_transfer()` to reject daemon-excluded files
    /// before accepting transfer data.
    pub fn daemon_filter_set(&self) -> Option<&FilterSet> {
        self.daemon_filter_set.as_ref()
    }

    /// Builds the module's filter list for one pass over incoming names,
    /// rooted at `dest_dir`.
    ///
    /// Returns `None` when the module declares no rules the pass could apply.
    ///
    /// The `dir-merge` directives join only when `--delete` is in effect. That
    /// is not a shortcut: on the receiving side upstream reads a per-directory
    /// merge file exclusively from the delete pass - `delete_in_dir()` calls
    /// `change_local_filter_dir()` for every content directory
    /// (`generator.c:375`) and the `delete_during` branch calls it for the rest
    /// (`generator.c:2362-2367`; `generator.c:3336-3338` under incremental
    /// recursion). Without `--delete` none of them runs, the mergelist stays
    /// empty, and `check_filter` finds nothing to recurse into, so the module's
    /// per-directory rules do not apply to the incoming names. MEASURED
    /// against a real rsync 3.5.0 daemon; see `receiver/daemon_filter.rs`.
    ///
    /// The module's plain rules always apply, with or without `--delete`.
    ///
    /// # Errors
    ///
    /// A merge file above the destination whose rules cannot be known.
    pub(in crate::receiver) fn daemon_filter_gate(
        &self,
        dest_dir: &std::path::Path,
    ) -> io::Result<Option<DaemonFilterGate>> {
        if let Some(gate) = self
            .daemon_gate
            .borrow()
            .as_ref()
            .filter(|gate| gate.is_for(dest_dir))
        {
            return Ok(Some(gate.clone()));
        }
        let merge_configs: &[filters::DirMergeConfig] = if self.config.flags.delete {
            &self.daemon_merge_configs
        } else {
            &[]
        };
        let mut gate = DaemonFilterGate::new(
            self.daemon_filter_set.as_ref(),
            merge_configs,
            dest_dir,
            self.config.connection.served_module_root(),
        );
        if let Some(gate) = &mut gate {
            gate.read_parent_rules()?;
        }
        self.daemon_gate.borrow_mut().clone_from(&gate);
        Ok(gate)
    }

    /// Reclaims heap data from the oldest unreclaimed INC_RECURSE segment.
    ///
    /// Frees PathBuf, dirname Arc, and extras Box allocations for all entries
    /// in the segment while keeping entries in place so NDX-based indexing
    /// remains valid. Advances `first_segment_idx` to the next segment.
    ///
    /// No-op when there is only one segment remaining or when all segments
    /// have already been reclaimed.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3326 flist_free()` - frees completed file list segments
    /// - `receiver.c:734` - `flist_free(first_flist)` in receiver transfer loop
    pub(in crate::receiver) fn reclaim_oldest_segment(&mut self) {
        let first = self.first_segment_idx;

        // Must have at least 2 segments to reclaim (keep the current one).
        if first + 1 >= self.ndx_segments.len() {
            return;
        }

        let start = self.ndx_segments[first].0;
        let end = self.ndx_segments[first + 1].0;

        logging::debug_log!(
            Pipeline,
            2,
            "reclaiming segment {} entries [{start}..{end})",
            first
        );

        // A segment the streaming receiver already released holds nothing.
        let lo = start.max(self.file_list.live_start());
        if lo < end {
            for entry in &mut self.file_list[lo..end] {
                entry.reclaim_heap_data();
            }
        }
        self.first_segment_idx += 1;
    }

    /// Whether the streaming receiver may drop a finished segment's entries
    /// once the sender has been told to free it.
    ///
    /// Hard links are the exception: follower resolution and the
    /// follower-itemize pass still walk earlier entries by index after the
    /// walk, so under `--hard-links` segments stay resident until finalize.
    pub(in crate::receiver) const fn releases_segments_locally(&self) -> bool {
        !self.config.flags.hard_links
    }

    /// Drops the entries of segment `segment_idx` - the oldest resident one -
    /// keeping its directories for the end-of-walk directory passes.
    ///
    /// Called when the sender echoes the per-segment `NDX_DONE` that freed the
    /// same list on its side.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:923-932` - `recv_files()` frees `first_flist` on that
    ///   echo.
    pub(in crate::receiver) fn release_segment_locally(&mut self, segment_idx: usize) {
        if !self.releases_segments_locally() || segment_idx + 1 >= self.ndx_segments.len() {
            return;
        }
        let end = self.ndx_segments[segment_idx + 1].0;
        let start = self.ndx_segments[segment_idx]
            .0
            .max(self.file_list.live_start());
        if start < end {
            let dirs = self.file_list[start..end]
                .iter()
                .enumerate()
                .filter(|(_, e)| e.is_dir())
                .map(|(i, e)| (start + i, e.clone()));
            self.released_dirs.extend(dirs);
        }
        self.file_list.release_before(end);
        self.first_segment_idx = self.first_segment_idx.max(segment_idx + 1);
    }

    /// Every directory entry of the list with its flat index, released ones
    /// included, in flat order.
    pub(in crate::receiver) fn dir_entries_indexed(
        &self,
    ) -> impl DoubleEndedIterator<Item = (usize, &FileEntry)> {
        self.released_dirs
            .iter()
            .map(|(i, e)| (*i, e))
            .chain(self.file_list.iter_indexed().filter(|(_, e)| e.is_dir()))
    }
}
