//! Transfer statistics types for the receiver role.
//!
//! Contains `TransferStats` (receiver-side transfer results) and
//! `SenderStats` (statistics received from the remote sender).

use std::path::PathBuf;

use protocol::stats::{CreatedStats, DeleteStats};

/// A single file-list entry captured for `--list-only` rendering.
///
/// In list-only mode the receiver renders the file list without requesting any
/// file data. Each active flist entry is snapshotted here so the client can
/// format the upstream listing line (perms / size / date / name).
///
/// # Upstream Reference
///
/// - `generator.c:1633` - `list_file_entry()` renders one line per flist entry
#[derive(Debug, Clone)]
pub struct ListOnlyEntry {
    /// Relative path of the entry within the transferred tree.
    pub path: PathBuf,
    /// Full Unix mode bits (file type + permissions).
    pub mode: u32,
    /// Logical size in bytes.
    pub size: u64,
    /// Modification time in whole seconds since the Unix epoch.
    pub mtime: i64,
    /// Sub-second component of the modification time, in nanoseconds.
    pub mtime_nsec: u32,
    /// Access time in whole seconds since the Unix epoch.
    ///
    /// Rendered as the ATIME column when `-U`/`--atimes` is active.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c` `list_file_entry()` - `F_ATIME(f)` field
    pub atime: i64,
    /// Sub-second component of the access time, in nanoseconds.
    pub atime_nsec: u32,
    /// Creation (birth) time in whole seconds since the Unix epoch.
    ///
    /// Rendered as the CRTIME column when `--crtimes` is active.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c` `list_file_entry()` - `F_CRTIME(f)` field
    pub crtime: i64,
    /// Sub-second component of the creation time, in nanoseconds.
    ///
    /// Always `0`: the flist `FileEntry` does not carry a crtime nanosecond
    /// component (only whole-second crtime is transmitted).
    pub crtime_nsec: u32,
    /// Symlink target when the entry is a symbolic link.
    pub symlink_target: Option<PathBuf>,
    /// Whether the entry is a symbolic link.
    pub is_symlink: bool,
}

/// Statistics from a receiver transfer operation.
///
/// Returned inside [`crate::ServerStats::Receiver`] after a successful receive.
/// Contains file counts, byte totals, metadata error records, and incremental-mode
/// statistics.
#[derive(Debug, Clone, Default)]
pub struct TransferStats {
    /// Number of files in the received file list.
    pub files_listed: usize,
    /// Directories in the received file list.
    ///
    /// Per-type tallies classified from the file list so the pulling client can
    /// reconstruct the `--stats` "Number of files" breakdown
    /// (`reg: R, dir: D, link: L, dev: V, special: S`). Upstream counts each
    /// type as the file list is transmitted/received and derives `reg` as the
    /// remainder; `files_listed` is the total, and `reg = files_listed - (dirs +
    /// symlinks + devices + specials)`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:751-767` / `flist.c:3346-3352` - `stats.num_dirs++` etc.
    /// - `main.c:413-420` - `output_itemized_counts()` derives `reg` as the
    ///   total minus the other four categories.
    pub num_dirs: u64,
    /// Symbolic links in the received file list (upstream `stats.num_symlinks`).
    pub num_symlinks: u64,
    /// Device nodes (block + character) in the received file list
    /// (upstream `stats.num_devices`).
    pub num_devices: u64,
    /// FIFOs and sockets in the received file list
    /// (upstream `stats.num_specials`).
    pub num_specials: u64,
    /// Number of files actually transferred.
    pub files_transferred: usize,
    /// Summed length of every transferred file (upstream: `total_transferred_size`).
    ///
    /// On a pull the local receiver computes this itself (`receiver.c:1050`
    /// `stats.total_transferred_size += F_LENGTH(file)`); upstream never sends
    /// it over the wire in `handle_stats()`, so the pulling client reports it
    /// straight from this locally accumulated total.
    pub transferred_file_size: u64,
    /// Total bytes received from the sender (file data, deltas, etc.).
    pub bytes_received: u64,
    /// Total bytes sent to the sender (signatures, file indices, etc.).
    ///
    /// This tracks data sent back during the transfer, such as signature blocks
    /// for delta generation and file index requests. Mirrors upstream rsync's
    /// `stats.total_written` tracking in `io.c:1047`.
    pub bytes_sent: u64,
    /// Total size of all source files in the file list.
    ///
    /// This is the sum of all file sizes from the received file list,
    /// used to calculate speedup ratio (total_size / bytes_transferred).
    pub total_source_bytes: u64,
    /// Raw wire bytes occupied by the received file list (`File list size`).
    ///
    /// Accumulated as the delta of the raw transport read counter across every
    /// `recv_file_list` span (initial list plus INC_RECURSE sub-lists), so it
    /// includes multiplex frame headers, the id lists, and the pre-30 io_error
    /// int - exactly the raw-descriptor span upstream measures. Never sent over
    /// the wire; each role prints its own local figure (`main.c:473`).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3233` - `start_read = stats.total_read;`
    /// - `flist.c:3437` - `stats.flist_size += stats.total_read - start_read;`
    pub flist_size: u64,
    /// Sender's `flist_buildtime` in milliseconds, as read from its stats
    /// trailer; 0 when absent (protocol < 29, or no trailer).
    ///
    /// A client receiver adopts the sender's figure and prints the
    /// "File list generation time" line only when it is non-zero
    /// (`main.c:397`, `main.c:475`).
    pub flist_buildtime_ms: u64,
    /// Sender's `flist_xfertime` in milliseconds, as read from its stats
    /// trailer; 0 when absent (`main.c:398`).
    pub flist_xfertime_ms: u64,
    /// Metadata errors encountered (path, error message).
    pub metadata_errors: Vec<(PathBuf, String)>,
    /// Accumulated I/O error flags from the sender's file list trailer.
    ///
    /// This bitfield uses the constants from [`crate::generator::io_error_flags`] and is
    /// propagated to the client summary so the exit code reflects any I/O
    /// errors that occurred during the transfer.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3171`: `write_int(f, ignore_errors ? 0 : io_error);`
    pub io_error: i32,
    /// Upstream's `got_xfer_error`: at least one `MSG_ERROR_XFER` frame arrived
    /// from the peer.
    ///
    /// This is the only thing that reports a missing source argument: upstream
    /// deliberately leaves `io_error` clear for `ENOENT` (`flist.c:3033-3037`), so
    /// the sender's `FERROR_XFER` frame is the sole carrier of the failure and
    /// this flag is what turns it into exit 23.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:1999`: `MSG_ERROR_XFER` -> `rwrite(FERROR_XFER, ...)`
    /// - `log.c:606-607`: `case FERROR_XFER: got_xfer_error = 1;`
    /// - `cleanup.c:236-237`: `io_error & IOERR_GENERAL || got_xfer_error` -> 23
    pub got_xfer_error: bool,

    // Incremental mode statistics
    /// Total entries received from wire (incremental mode).
    pub entries_received: u64,
    /// Directories successfully created (incremental mode).
    pub directories_created: u64,
    /// Directories that failed to create (incremental mode).
    pub directories_failed: u64,
    /// Files skipped due to failed parent directory (incremental mode).
    pub files_skipped: u64,

    /// Breakdown of extraneous items deleted at the destination (`--delete`).
    pub delete_stats: DeleteStats,

    /// Per-type tally of entries created at the destination (destination absent
    /// before the transfer), reconstructed locally from the `ITEM_IS_NEW`
    /// itemize flags. Never sent over the wire - upstream recomputes the
    /// "Number of created files" breakdown on the client from its own itemize
    /// pass, and this mirrors that for a remote pull.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:999-1013` - `stats.created_*++` under `ITEM_IS_NEW`.
    pub created_stats: CreatedStats,

    /// Whether deletion was stopped due to `--max-delete` limit.
    ///
    /// When true, the caller should report exit code 25 (`RERR_DEL_LIMIT`).
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3454-3458` - skipped deletions set `IOERR_DEL_LIMIT`
    /// - `cleanup.c:232-233` - `IOERR_DEL_LIMIT` maps to exit 25
    pub delete_limit_exceeded: bool,

    /// Total literal (new) data bytes written during delta application.
    ///
    /// Accumulated from per-file delta token processing. Literal tokens carry
    /// data that does not match any block in the basis file.
    ///
    /// # Upstream Reference
    ///
    /// - `match.c:536` - `stats.literal_data += data_transfer`
    pub literal_data: u64,

    /// Total matched (reused) data bytes during delta application.
    ///
    /// Accumulated from per-file delta token processing. Matched tokens
    /// reference blocks copied from the basis file.
    ///
    /// # Upstream Reference
    ///
    /// - `match.c:151` - `stats.matched_data += s->sums[i].len`
    pub matched_data: u64,

    /// Distinct 4 KiB logical blocks written across every received file.
    ///
    /// Counted unconditionally; a server receiver reports it to the client in
    /// `MSG_BLOCK_STATS` when the negotiated protocol is 33 or newer.
    ///
    /// # Upstream Reference
    ///
    /// - `fileio.c:236-261` - `track_block_touches()` accumulates it
    /// - `main.c:1205-1209` - `do_recv()` sends it after `NDX_DONE`
    pub touched_blocks_4k: u64,

    /// Number of files that were retransmitted due to checksum verification failure.
    ///
    /// Mirrors upstream rsync's redo mechanism where files that fail whole-file
    /// checksum after delta application are re-requested with an empty basis
    /// (whole-file transfer) in phase 2.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1537` - `send_msg_int(MSG_REDO, ndx)` queues for redo
    /// - `generator.c:3137-3181` - `check_for_finished_files()` processes the
    ///   redo queue in phase 2
    pub redo_count: usize,

    /// Sub-list segments the INC_RECURSE streaming driver released mid-walk.
    ///
    /// Counts the per-segment `NDX_DONE`s written during the transfer walk to
    /// free the sender's lookahead window, before the finalize handshake emits
    /// the remainder. Always 0 on the batch drivers. Local diagnostic only;
    /// never sent over the wire.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3183-3190` - `check_for_finished_files()` writes `NDX_DONE`
    ///   for each completed flist while the walk is still running.
    pub segments_released_mid_walk: usize,

    /// File-list entries captured for `--list-only` rendering.
    ///
    /// Populated only in list-only mode; empty otherwise. The client converts
    /// these into metadata-bearing summary events so the listing can be printed.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:1633` - `list_file_entry()` per-entry render
    pub list_only_entries: Vec<ListOnlyEntry>,
}

/// Statistics received from the remote sender after transfer completion.
///
/// The sender transmits these statistics over the wire after the transfer
/// loop finishes but before the goodbye handshake. The receiver uses them
/// to compute the speedup ratio displayed in `--stats` output.
#[derive(Debug, Clone, Default)]
pub struct SenderStats {
    /// Total bytes read by the sender during transfer.
    pub total_read: u64,
    /// Total bytes written by the sender during transfer.
    pub total_written: u64,
    /// Total size of all source files.
    pub total_size: u64,
    /// File list build time in milliseconds (protocol 29+).
    pub flist_buildtime_ms: Option<u64>,
    /// File list transfer time in milliseconds (protocol 29+).
    pub flist_xfertime_ms: Option<u64>,
}
