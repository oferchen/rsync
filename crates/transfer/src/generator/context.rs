//! `GeneratorContext` definition and inherent methods shared across the
//! generator role's submodules.
//!
//! The context holds protocol state, configuration, the running file list,
//! filter chain, accumulated statistics, and incremental-recursion state.
//! Construction-time setup happens in [`GeneratorContext::new`]; the full send
//! workflow is driven by the `transfer` submodule via `GeneratorContext::run`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use ::filters::FilterChain;
use protocol::flist::{DualFileList, FileEntry};
use protocol::idlist::IdList;
use protocol::stats::DeleteStats;
use protocol::{CompatibilityFlags, NegotiationResult, ProtocolVersion};

use super::diagnostics::{NDX_CONVERT_CALLS, NDX_CONVERT_CMPS, partition_point_depth};
use super::io_error_flags;
use super::ndx_map::{NdxOutOfRange, NdxSlot};
use super::segments::IncrementalState;
use super::timing::TransferTiming;
use super::{itemize, open_source};
use crate::config::ServerConfig;
use crate::handshake::HandshakeResult;
use crate::transfer_state::TransferPipeline;

/// Concrete source-file descriptor surfaced by `open_source_unbuffered`.
///
/// NSV-1: `RawFd` on Unix so the daemon SERVE path can later engage a zero-copy
/// file->socket sender. `!()` collapses to unit on non-unix where no fd exists;
/// the value is always `None` there.
#[cfg(unix)]
pub(crate) type SourceFd = std::os::fd::RawFd;
/// Non-unix placeholder for the source descriptor (never populated).
#[cfg(not(unix))]
pub(crate) type SourceFd = ();

/// Context for the generator role during a transfer.
///
/// Holds protocol state, configuration, file list, and filter rules needed
/// to drive the send loop. Created via [`GeneratorContext::new`] from a
/// completed [`HandshakeResult`] and [`ServerConfig`], then executed with
/// [`GeneratorContext::run`].
///
/// See the [module-level documentation](crate::generator) for the full send workflow.
#[derive(Debug)]
pub struct GeneratorContext {
    /// Negotiated protocol version.
    pub(crate) protocol: ProtocolVersion,
    /// Server configuration.
    pub(crate) config: ServerConfig,
    /// List of files to send (contains relative paths for wire transmission).
    ///
    /// **Invariant**: `file_list` and `source_bases` must always have the same length.
    /// Use [`Self::push_file_item`] to add entries and [`Self::clear_file_list`] to clear.
    pub(crate) file_list: DualFileList,
    /// Interned source-directory base for each file in `file_list` (parallel array).
    ///
    /// The on-disk path used to open a source file for delta generation is
    /// `base.join(entry.name())` (see [`Self::reconstruct_source_path`]). Storing
    /// only the base - which is identical for every entry produced by a single
    /// source argument - lets all those entries share one `Arc<Path>` allocation
    /// instead of each owning a full `PathBuf` that redundantly re-stores the
    /// entry's relative name. At scale this removes the per-file path bytes (and
    /// their allocator overhead) from the sender's resident set; the name bytes
    /// already live in the `FileEntry`.
    ///
    /// **Invariant**: `file_list[i]` corresponds to `source_bases[i]` for all
    /// valid indices, and `reconstruct_source_path(i)` reproduces the exact
    /// on-disk path the walk recorded for entry `i`.
    pub(crate) source_bases: Vec<Arc<Path>>,
    /// The file behind each entry of `file_list` (parallel array): the one
    /// listed, then the one opened for sending. Empty unless
    /// [`Self::tracks_source_inodes`].
    ///
    /// 3.5.2 keeps no such record and compares only size and time before a
    /// removal (sender.c:451-460); this keeps a file that was never copied.
    pub(crate) source_inodes: Vec<fast_io::InodeId>,
    /// Send position of each entry in `file_list` (parallel array, filled by
    /// the sort).
    ///
    /// The sender builds its list in the order upstream's `send_file_name()`
    /// calls emit it, which is the order the entries go out on the wire; the
    /// list is then sorted so NDX values follow `f_name_cmp`. This records,
    /// for each sorted entry, where the walk put it. Only the order within one
    /// sub-list is meaningful.
    ///
    /// upstream: flist.c:3057-3070 - `send_file_list()` writes each entry as it
    /// is made and sorts afterwards.
    pub(crate) send_positions: Vec<u32>,
    /// One-entry interning cache for [`Self::push_file_item`].
    ///
    /// Consecutive entries from the same source argument derive the identical
    /// base, so caching the last `Arc<Path>` collapses them onto a single shared
    /// allocation without the overhead of a full interning map.
    pub(in crate::generator) last_source_base: Option<Arc<Path>>,
    /// The operand directory entered last; held only in a session that
    /// removes source files or re-reads xattrs.
    #[cfg(unix)]
    pub(in crate::generator) operand_dir: Option<super::operand_dir::OperandDir>,
    /// One-entry interning cache for the entry dirname, used by
    /// [`Self::push_file_item`].
    ///
    /// `FileEntry::new_*` derives the dirname from the entry name and gives
    /// every entry its own `Arc<Path>`, so a sender walking a directory of N
    /// files allocates the same directory string N times. A recursive walk
    /// visits a directory's children consecutively, so a single-slot cache
    /// collapses them onto one allocation - the same reason upstream can get
    /// away with one cached string rather than a map.
    ///
    /// This shares the allocation only; the dirname value is unchanged, and
    /// the receiver already does the equivalent through its `PathInterner`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1772-1782` - `make_file()` reallocates `lastdir` only when
    ///   the directory prefix differs from the previous entry's.
    /// - `flist.c:1908-1909` - `file->dirname = lastdir` aliases that one
    ///   string from every entry in the directory.
    last_dirname: Option<Arc<Path>>,
    /// Whether the operand being walked is an absolute `--relative` one, whose
    /// names are sent with their leading `/` (upstream: flist.c:2887-2888).
    /// Stamped onto every entry pushed while it is set.
    pub(crate) rooted_names: bool,
    /// Per-directory scoped filter chain for file list building and deletion.
    ///
    /// Combines global filter rules (from command-line or wire) with per-directory
    /// merge files (`.rsync-filter`). During `walk_path()`, the chain pushes/pops
    /// scoped rules as directories are entered and left.
    ///
    /// # Upstream Reference
    ///
    /// - `exclude.c:push_local_filters()` / `pop_local_filters()`
    pub(crate) filter_chain: FilterChain,
    /// Negotiated checksum and compression algorithms from Protocol 30+ capability negotiation.
    /// None for protocols < 30 or when negotiation was skipped.
    pub(crate) negotiated_algorithms: Option<NegotiationResult>,
    /// Compatibility flags exchanged during protocol setup.
    ///
    /// Controls protocol-specific behaviors like incremental recursion (`INC_RECURSE`),
    /// checksum seed ordering (`CHECKSUM_SEED_FIX`), and file list encoding (`VARINT_FLIST_FLAGS`).
    /// None for protocols < 30 or when compat exchange was skipped.
    pub(crate) compat_flags: Option<CompatibilityFlags>,
    /// Checksum seed for XXHash algorithms.
    pub(crate) checksum_seed: i32,
    /// Timing and byte-count statistics for the transfer.
    pub(crate) timing: TransferTiming,
    /// Collected UID mappings for name-based ownership transfer.
    pub(crate) uid_list: IdList,
    /// Collected GID mappings for name-based ownership transfer.
    pub(crate) gid_list: IdList,
    /// I/O error flags accumulated during file list building and transfer.
    /// Uses [`io_error_flags`] constants (IOERR_GENERAL, IOERR_VANISHED, etc.).
    pub(crate) io_error: i32,
    /// Set once any `FERROR_XFER` diagnostic has been raised by this side or
    /// received from the peer.
    ///
    /// Distinct from [`Self::io_error`]: `io_error` is a wire field the sender
    /// hands the receiver to inhibit deletions, whereas this flag never leaves
    /// the process and only decides the final exit code.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:337-338` - `case FERROR_XFER: got_xfer_error = 1;`
    /// - `cleanup.c:217-218` - `got_xfer_error` maps a zero exit to `RERR_PARTIAL`
    pub(crate) got_xfer_error: bool,
    /// Diagnostics raised by the file-list walk, paired with the upstream log
    /// class that decides how a server frames them.
    ///
    /// The walk runs before any writer is in scope, so the text is held here
    /// and drained by
    /// [`flush_flist_diagnostics`](Self::flush_flist_diagnostics) once the
    /// orchestrator can reach the wire. Each entry already carries its trailing
    /// newline, matching upstream's `rwrite()` payload.
    pub(crate) pending_flist_diagnostics: Vec<(super::protocol_io::SenderDiagnostic, String)>,
    /// Incremental recursion (INC_RECURSE) state for segmented file list sending.
    pub(crate) incremental: IncrementalState,
    /// Whether the lazy on-demand INC_RECURSE flist producer is driving
    /// this transfer. Set by [`build_file_list`](Self::build_file_list) when the
    /// staging flag and option set make lazy building byte-neutral (see
    /// [`Self::lazy_producer_eligible`]); read by the partition seam and the
    /// transfer loop to route sub-list building through the producer instead of
    /// the eager whole-tree walk. Default `false` keeps every transfer eager.
    pub(crate) lazy_producer_active: bool,
    /// On-demand sub-list producer state, present only while
    /// `lazy_producer_active`. Seeded from the initial segment by
    /// [`partition_file_list_for_inc_recurse`](Self::partition_file_list_for_inc_recurse)
    /// and consumed by
    /// [`produce_next_lazy_segment`](Self::produce_next_lazy_segment).
    pub(crate) lazy_producer: Option<super::LazyFlistProducer>,
    /// The dot-dir transfer root's per-directory merge scope, held from the
    /// lazy producer's one-level root scan until
    /// [`seed_lazy_producer`](Self::seed_lazy_producer) adopts it at depth 0.
    pub(crate) lazy_root_scope: Option<filters::DirFilterGuard>,
    /// Test-only override for [`Self::lazy_flist`], so unit tests can force the
    /// lazy producer on or off deterministically without mutating the
    /// process-global `OC_RSYNC_LAZY_FLIST` env var (which is `unsafe` to set
    /// under Rust 2024 and racy across a shared process). `None` in production
    /// and by default; only the in-crate tests set it.
    #[cfg(test)]
    pub(crate) lazy_flist_override: Option<bool>,
    /// Test-only hook run before every source open (see
    /// `open_source::SourceOpen::with_before_open`), so a test can swap the
    /// source between the file-list stat and the sender's open
    /// deterministically. `None` by default.
    #[cfg(test)]
    pub(crate) before_source_open: Option<fn(&std::path::Path)>,
    /// The device `-x` compares a recursed directory against: the device of
    /// the operand being listed, or of the directory an incremental sub-list
    /// expands.
    ///
    /// upstream: flist.c:107 `filesystem_dev`, set at flist.c:3000-3001 and
    /// :2591.
    pub(crate) filesystem_dev: Option<u64>,
    /// Test-only device override for the `-x` boundary check: returns the
    /// device to use for a path, or `None` to keep the real one. Lets a test
    /// place a directory on "another filesystem" without a mount.
    #[cfg(test)]
    pub(crate) device_override: Option<fn(&std::path::Path) -> Option<u64>>,
    /// Accumulated deletion statistics received via NDX_DEL_STATS messages.
    /// (upstream: main.c:238-247 `read_del_stats()`)
    pub(crate) delete_stats: DeleteStats,
    /// Counters from an `NDX_DEL_STATS` read during the goodbye, owed back to
    /// the client by a server sender before its goodbye `NDX_DONE`
    /// (upstream: rsync.c:339-341).
    pub(crate) del_stats_echo: Option<DeleteStats>,
    /// Per-type file-list tallies and `total_size`, accumulated as each entry
    /// is written to the wire (upstream: `send_file_entry()`, flist.c:650-667,
    /// 690-691). Feeds the `--stats` "Number of files" breakdown and the real
    /// "Total file size" on a push; accumulated at send time because
    /// INC_RECURSE drains sent segments from `file_list`.
    pub(crate) flist_send_stats: super::FlistSendStats,
    /// Per-operation thresholds for switching between sequential and parallel execution.
    ///
    /// Different operations have different overhead profiles: CPU-bound signature
    /// computation benefits from parallelism at lower counts than I/O-bound stat calls.
    pub(crate) parallel_thresholds: crate::parallel_io::ParallelThresholds,
    /// Directory the sender is serving from, i.e. upstream's `curr_dir`.
    ///
    /// Upstream's sender `push_dir()`s into the `dir` half of each positional's
    /// `dir`/`fn` split (flist.c:2850-2861) before walking it, and
    /// `full_fname()` renders every diagnostic path relative to that directory.
    /// oc-rsync never `chdir()`s, so the same directory - the walk `base` - is
    /// recorded here as each source entry is walked and consumed by
    /// [`full_fname_paths`](Self::full_fname_paths).
    ///
    /// Only a daemon server reads it. Outside a module the walk `base` may be
    /// the operand spelling the user typed, which is not upstream's absolute
    /// `curr_dir`; that case uses the process working directory instead, which
    /// is what upstream's `getcwd()`-seeded global holds for a process that
    /// never `chdir()`s.
    pub(crate) curr_dir: Option<PathBuf>,
    /// The source directories opened in the literal form, with the user's
    /// spelling. Empty except on Windows.
    ///
    /// Each comes with the base its entries share in `source_bases`: two
    /// spellings of one directory open the same path, so only the identity of
    /// the base tells which of them an entry was named by.
    pub(crate) literal_sources: Vec<(Arc<Path>, fast_io::LiteralRoot)>,
    /// Transfer pipeline FSM tracking the current protocol phase.
    ///
    /// Enforces the linear phase progression through the transfer lifecycle.
    /// Initialized at `FilterExchange` by `run_server_with_handshake` and
    /// advanced through `FileListTransfer`, `DeltaTransfer`, `Finalization`,
    /// and `Complete` as the generator progresses.
    pub(crate) pipeline: TransferPipeline,
    /// Batch file to receive the `--write-batch` stats trailer, set only when
    /// this process is a client SENDER recording a batch.
    ///
    /// This is upstream's `batch_fd`, deliberately distinct from the wire
    /// writer: a client sender never puts its stats on the wire, it writes
    /// them straight into the batch between the last transfer write and the
    /// goodbye `NDX_DONE` (which does ride the wire, and so is teed).
    /// Ordering is what makes the batch replayable, so the write has to happen
    /// here rather than after the transfer returns.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:374-383` - `handle_stats()` `else if (write_batch)` arm,
    ///   reached only when `am_sender` and `!am_server`.
    pub(crate) batch_stats_sink: Option<BatchStatsSink>,
    /// Shared handle on the raw wire byte counter for bytes written to the
    /// transport, below multiplex framing (upstream `stats.total_written`,
    /// io.c:977). Sampled at the `handle_stats` point (main.c:1005-1006) so the
    /// sender reports raw wire bytes - the count the client sender prints and the
    /// server sender transmits over the wire - instead of a logical token tally.
    /// `None` in unit tests, where the logical fallback is used.
    pub(crate) wire_write_counter: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// Shared handle on the raw wire byte counter for bytes read from the
    /// transport (upstream `stats.total_read`, io.c:938). Sampled alongside
    /// [`Self::wire_write_counter`] at the `handle_stats` point. `None` in unit
    /// tests, where the logical fallback is used.
    pub(crate) wire_read_counter: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// Whether the RECEIVING peer can set symlink timestamps (upstream's
    /// `receiver_symlink_times`, compat.c:92). Computed once at construction from
    /// the receiver's advertised capability - the client's `'L'` letter when we
    /// are the server, else the negotiated `CF_SYMLINK_TIMES` flag - and consulted
    /// only by [`Self::itemize_context`] to pick the position-4 `t`/`T` glyph for
    /// a symlink. Distinct from this process's own platform capability: a Unix
    /// server-sender must not itemize a symlink time a non-Unix receiver cannot
    /// apply (upstream compat.c:775-782).
    pub(crate) receiver_symlink_times: bool,
    /// True when this server sender must write per-file lines to a daemon
    /// module's log file (`transfer logging = yes`), regardless of the client's
    /// `-i`. Mirrors upstream `sender.c:508` (`itemizing = logfile_format_has_i`),
    /// which routes every processed entry through
    /// `maybe_log_item()`/`log_item(FLOG)`.
    pub(crate) daemon_log_active: bool,
    /// Whether the module's `log format` contains a `%i` escape (upstream
    /// `logfile_format_has_i`). Gates non-transfer items; transfers always log.
    pub(crate) daemon_logfile_format_has_i: bool,
    /// Daemon-log writer for the diagnostics this sender frames to the peer;
    /// `None` unless a daemon module logs to a file.
    pub(crate) daemon_log_sink: Option<crate::progress::SharedDaemonLog>,
    /// Per-file daemon-log rows collected during the send, keyed by flist index
    /// so they flush in the order upstream logs them. Each row is
    /// `(transfer-relative name, file length, rendered %i string)`.
    pub(crate) daemon_log_rows: std::cell::RefCell<crate::progress::DaemonLogRows>,
    /// Each distinct ACL pair the file-list build read, held once for the
    /// run; entries keep only their slot.
    pub(in crate::generator) sender_acl_table: std::cell::RefCell<super::file_list::SenderAclTable>,
    /// The confinement root every source open of this transfer shares, built
    /// on first use from [`Self::confine_root`]; `Some(None)` when the
    /// transfer is not confined. Sharing it is what lets the root be opened
    /// once and the current directory be held across files.
    pub(crate) confined_source_root: std::sync::OnceLock<Option<Arc<fast_io::ConfinedSourceRoot>>>,
    /// The explicit source roots a non-daemon sender pinned by identity while
    /// building the file list; content opens resolve beneath them.
    ///
    /// upstream: `flist.c:241-243` `sender_source_roots`
    pub(crate) source_roots: Arc<fast_io::SourceRoots>,
    /// The held `--files-from` base the list entries resolve beneath through
    /// the ownership walk; `None` whenever
    /// [`Self::filesfrom_owner_walk_active`] does not hold.
    #[cfg(unix)]
    pub(crate) files_from_base: Option<Arc<fast_io::FilesFromBase>>,
    /// The stat of `.` in the `--files-from` directory just entered, handed to
    /// the walk of a dot-dir line so `.` is answered from the opened directory
    /// instead of a second resolution by path.
    ///
    /// upstream: flist.c:2927-2948 - change_pathname() enters the directory,
    /// then the `.` name is stat'd inside it.
    pub(crate) files_from_dir_metadata: Option<io::Result<fast_io::EntryMetadata>>,
    /// The last whole-file sum sent, which `%C` shows for a transfer
    /// (upstream's `sender_file_sum` global).
    pub(crate) sender_file_sum: std::cell::Cell<[u8; crate::progress::MAX_FILE_SUM_LEN]>,
    /// `(%b, %c)` for the transfer about to be logged: payload written and
    /// read since the file's attributes were read.
    pub(crate) daemon_log_byte_counts: std::cell::Cell<(u64, u64)>,
}

/// Handle on the `--write-batch` file, held by a client sender so it can write
/// the stats trailer without routing it through the wire writer.
///
/// A newtype only so the enclosing [`GeneratorContext`] can keep deriving
/// `Debug`, which a bare `dyn Write` cannot.
#[derive(Clone)]
pub(crate) struct BatchStatsSink(pub(crate) Arc<Mutex<dyn std::io::Write + Send>>);

impl std::fmt::Debug for BatchStatsSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BatchStatsSink")
    }
}

impl GeneratorContext {
    /// Returns the path context [`crate::full_fname::full_fname`] renders
    /// against.
    ///
    /// Both of upstream's axes are answered here, and they are answered
    /// separately. The ` (in MODULE)` suffix needs a selected module
    /// (`module_id >= 0`); the `curr_dir + module_dirlen` prefix does not, so a
    /// process serving no module still renders against its working directory
    /// rather than dropping the anchor with the module name.
    ///
    /// The module root doubles as `curr_dir` until the walk records one,
    /// matching a server that has only `chdir()`ed into the module root
    /// (`clientserver.c:1059`) and not yet into a source argument.
    ///
    /// # Upstream Reference
    ///
    /// - `util1.c:1540-1547` - `p1 = curr_dir + module_dirlen` computed
    ///   unconditionally; `util1.c:1548` - `if (module_id >= 0)` gating only
    ///   the suffix.
    pub(crate) fn full_fname_paths(&self) -> crate::full_fname::FullFnamePaths<'_> {
        let connection = &self.config.connection;
        match (
            connection.daemon_module.as_deref(),
            connection.served_root.as_ref(),
        ) {
            (Some(module), Some(served)) => crate::full_fname::FullFnamePaths::daemon(
                module,
                served,
                self.curr_dir.as_deref().unwrap_or(served.path()),
            )
            .sender(),
            _ => crate::full_fname::FullFnamePaths::non_daemon(),
        }
    }

    /// Creates a new generator context from a completed handshake and server config.
    ///
    /// Initializes protocol state, INC_RECURSE NDX offset, and empty file list.
    /// Call [`build_file_list`](Self::build_file_list) to populate entries, then
    /// [`run`](Self::run) to execute the transfer.
    /// The `pipeline` parameter carries the transfer FSM state from the
    /// orchestration layer. It should be at `FilterExchange` when the
    /// generator is created.
    #[must_use]
    pub fn new(
        handshake: &HandshakeResult,
        config: ServerConfig,
        pipeline: TransferPipeline,
    ) -> Self {
        // upstream: flist.c:3212 - ndx_start = inc_recurse ? 1 : 0
        let inc_recurse = handshake
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::INC_RECURSE));
        let initial_ndx_start = i32::from(inc_recurse);

        // upstream: compat.c:665-667 - legacy (protocol < 30) peers verify the
        // append prefix, so promote plain `--append` to `--append-verify`.
        let mut config = config;
        config.promote_append_mode_for_protocol(handshake.protocol);

        // upstream: compat.c:775-782 - on the sender, `receiver_symlink_times`
        // reflects the RECEIVER's capability, not our own platform. When we are
        // the server the receiver is the client, whose `'L'` letter rides
        // `client_info` (the `-e` string in `client_args` for daemon mode, or the
        // compact `flag_string` for SSH mode). When we are a client sender it is
        // the negotiated `CF_SYMLINK_TIMES` flag. Computed once here so
        // `itemize_context` renders the position-4 `t`/`T` symlink glyph
        // correctly even when a non-Unix receiver pulls from this Unix server.
        let am_server = !config.connection.client_mode;
        let client_info = if am_server {
            crate::setup::resolve_server_client_info(
                handshake.client_args.as_deref(),
                &config.flag_string,
            )
        } else {
            std::borrow::Cow::Borrowed("")
        };
        let receiver_symlink_times = crate::setup::sender_receiver_symlink_times(
            am_server,
            &client_info,
            handshake.compat_flags,
        );

        Self {
            protocol: handshake.protocol,
            config,
            file_list: DualFileList::new(),
            source_bases: Vec::new(),
            source_inodes: Vec::new(),
            send_positions: Vec::new(),
            last_source_base: None,
            #[cfg(unix)]
            operand_dir: None,
            last_dirname: None,
            rooted_names: false,
            filter_chain: FilterChain::empty(),
            negotiated_algorithms: handshake.negotiated_algorithms,
            compat_flags: handshake.compat_flags,
            checksum_seed: handshake.checksum_seed,
            timing: TransferTiming::new(),
            uid_list: IdList::new(),
            gid_list: IdList::new(),
            io_error: 0,
            got_xfer_error: false,
            pending_flist_diagnostics: Vec::new(),
            incremental: IncrementalState::new(initial_ndx_start),
            lazy_producer_active: false,
            lazy_producer: None,
            lazy_root_scope: None,
            #[cfg(test)]
            lazy_flist_override: None,
            #[cfg(test)]
            before_source_open: None,
            filesystem_dev: None,
            #[cfg(test)]
            device_override: None,
            delete_stats: DeleteStats::new(),
            del_stats_echo: None,
            flist_send_stats: super::FlistSendStats::default(),
            parallel_thresholds: crate::parallel_io::ParallelThresholds::default(),
            curr_dir: None,
            literal_sources: Vec::new(),
            pipeline,
            batch_stats_sink: None,
            wire_write_counter: None,
            wire_read_counter: None,
            receiver_symlink_times,
            daemon_log_active: false,
            daemon_logfile_format_has_i: false,
            daemon_log_sink: None,
            daemon_log_rows: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            sender_acl_table: std::cell::RefCell::default(),
            confined_source_root: std::sync::OnceLock::new(),
            source_roots: Arc::new(fast_io::SourceRoots::new()),
            #[cfg(unix)]
            files_from_base: None,
            files_from_dir_metadata: None,
            sender_file_sum: std::cell::Cell::new([0; crate::progress::MAX_FILE_SUM_LEN]),
            daemon_log_byte_counts: std::cell::Cell::new((0, 0)),
        }
    }

    /// Arms per-file daemon-log collection for a server sender whose module has
    /// `transfer logging = yes`, recording whether the `log format` carries `%i`.
    ///
    /// upstream: sender.c:508 `itemizing = am_server ? logfile_format_has_i : ...`.
    pub fn enable_daemon_log(&mut self, format_has_i: bool) {
        self.daemon_log_active = true;
        self.daemon_logfile_format_has_i = format_has_i;
    }

    /// Routes each diagnostic this sender frames for the peer to the daemon log.
    ///
    /// upstream: log.c:392-412 - a daemon's `rwrite()` logs every message before
    /// framing it, whether or not the module has `transfer logging`.
    pub fn set_daemon_log_sink(&mut self, log: crate::progress::SharedDaemonLog) {
        self.daemon_log_sink = Some(log);
    }
    /// The `(%b, %c)` pair a log line prints for the entry carrying `iflags`.
    ///
    /// upstream: log.c:789-796 - both are 0 without `ITEM_TRANSFER`; a
    /// sender's `%b` is the data written and its `%c` the data read since
    /// `remember_initial_stats()` (sender.c:645).
    pub(crate) fn transfer_byte_counts(&self, iflags: &super::item_flags::ItemFlags) -> (u64, u64) {
        if iflags.raw() & super::item_flags::ItemFlags::ITEM_TRANSFER != 0 {
            self.daemon_log_byte_counts.get()
        } else {
            (0, 0)
        }
    }

    /// Collects one per-file daemon-log row when daemon transfer logging is armed.
    ///
    /// The daemon sender's own FLOG write, independent of the client's `-i`.
    /// Transferred items always log (upstream `sender.c:795` `log_item()` is
    /// unconditional given `logfile_format`); non-transfer items follow
    /// `maybe_log_item()`'s `am_server` gate (`log.c:875-885`): logged only when
    /// the format carries `%i` and the item is significant or names an alternate
    /// basis. The `%i` string uses `is_sender = true` so the direction glyph is
    /// `<` (op `send`, upstream `log.c:792-795` / `log.c:958`).
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:500` - `itemizing = am_server ? logfile_format_has_i : ...`
    /// - `sender.c:585` - `maybe_log_item(file, iflags, itemizing, xname)`
    /// - `sender.c:787` - `log_item(log_code, file, iflags, NULL)` per transfer
    pub(crate) fn record_daemon_log(
        &self,
        ndx: usize,
        iflags: &super::item_flags::ItemFlags,
        xname: Option<&[u8]>,
    ) {
        if !self.daemon_log_active || ndx >= self.file_list.len() {
            return;
        }
        let is_transfer = iflags.raw() & super::item_flags::ItemFlags::ITEM_TRANSFER != 0;
        if !is_transfer {
            let significant = iflags.has_significant_flags();
            let xname_nonempty = xname.is_some_and(|b| !b.is_empty());
            if !self.daemon_logfile_format_has_i || !(significant || xname_nonempty) {
                return;
            }
        }
        let entry = &self.file_list[ndx];
        let ctx = self.itemize_context();
        let itemize = itemize::format_iflags(iflags, entry, true, &ctx);
        // upstream: log.c `case 'G'` - the sender never sets FLAG_SKIP_GROUP,
        // so the entry's gid (present only under -g) is logged as is.
        // upstream: log.c `case 'b'`/`case 'c'` - a sender's `%b` is the data
        // written and its `%c` the data read (the block sums) for a transfer.
        let (written, read) = self.transfer_byte_counts(iflags);
        let row = crate::progress::DaemonLogRow::new(
            entry,
            itemize,
            entry.gid(),
            entry.link_target().cloned(),
            xname,
            self.daemon_log_checksum(entry, is_transfer),
        )
        .with_byte_counts(written, read)
        .with_dir(self.daemon_log_dir(ndx));
        self.daemon_log_rows
            .borrow_mut()
            .entry(ndx)
            .or_default()
            .push(row);
    }

    /// The source directory of entry `ndx` below the daemon module root, which
    /// `%f` joins in front of the name.
    ///
    /// upstream: log.c `case 'f'` - a sender joins `F_PATHNAME(file)`, the
    /// `dir` half of the positional the entry came from (flist.c:2848-2877),
    /// which a daemon sender resolves from the module root.
    fn daemon_log_dir(&self, ndx: usize) -> PathBuf {
        let (Some(base), Some(root)) = (
            self.source_bases.get(ndx),
            self.config.connection.daemon_module_root.as_deref(),
        ) else {
            return PathBuf::new();
        };
        base.strip_prefix(root).unwrap_or(base).to_path_buf()
    }

    /// Remembers the whole-file sum just sent, for the next `%C` log row.
    ///
    /// upstream: match.c:488 `sum_end(sender_file_sum)` - a global that
    /// `log_item()` (sender.c:787) reads after `match_sums()` returns.
    pub(super) fn note_sender_file_sum(&self, sum: &[u8]) {
        if self.daemon_log_active {
            self.sender_file_sum.set(crate::progress::file_sum_buf(sum));
        }
    }

    /// Renders the `%C` field for a logged entry.
    fn daemon_log_checksum(&self, entry: &protocol::flist::FileEntry, is_transfer: bool) -> String {
        crate::progress::LogChecksumFormat::new(self.get_checksum_algorithm(), self.protocol)
            .render(
                entry,
                self.config.flags.checksum,
                is_transfer,
                &self.sender_file_sum.get(),
            )
    }

    /// Drains the collected per-file daemon-log rows in ascending flist-index
    /// order for the daemon driver to write to the module log file.
    pub fn drain_daemon_log_rows(&self) -> crate::progress::DaemonLogRows {
        std::mem::take(&mut *self.daemon_log_rows.borrow_mut())
    }

    /// Attaches the raw wire byte counters used for `handle_stats()` reporting.
    ///
    /// Both counters must wrap the raw transport (below multiplex framing),
    /// matching upstream's descriptor counters `stats.total_written` (io.c:977)
    /// and `stats.total_read` (io.c:938). Must be set before [`run`](Self::run)
    /// for the sender to report raw wire byte totals.
    pub fn set_wire_counters(
        &mut self,
        write_counter: Arc<std::sync::atomic::AtomicU64>,
        read_counter: Arc<std::sync::atomic::AtomicU64>,
    ) {
        self.wire_write_counter = Some(write_counter);
        self.wire_read_counter = Some(read_counter);
    }

    /// Creates a generator context for unit testing with a default pipeline.
    ///
    /// The pipeline is initialized at `FilterExchange`, matching the state
    /// when a real `run_server_with_handshake` dispatches to the generator.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_for_test(handshake: &HandshakeResult, config: ServerConfig) -> Self {
        let mut pipeline = TransferPipeline::new(crate::role::ServerRole::Generator);
        pipeline
            .advance_to(crate::transfer_state::TransferPhase::FilterExchange)
            .expect("test pipeline advance");
        Self::new(handshake, config, pipeline)
    }

    /// Resolves a wire NDX the receiver sent to the flat `file_list` index of
    /// the entry it names: the one gate every peer-supplied index passes before
    /// the sender touches an entry.
    ///
    /// Under INC_RECURSE the remote generator itemizes a directory by sending
    /// its sub-list's gap NDX `ndx_start - 1` (generator.c:2787), which
    /// resolves to that sub-list's owning directory, so a directory row prints
    /// `.d.. sub/` rather than the previous segment's trailing file.
    ///
    /// # Errors
    ///
    /// A `RERR_PROTOCOL`-tagged error, in upstream's wording, for an index no
    /// live sub-list owns - past the newest list sent or in one already freed -
    /// and for the gap of a list that has no directory.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:394` - `read_ndx_and_attrs()` calls
    ///   `flist_for_ndx(ndx, "read_ndx_and_attrs")` for every index it returns.
    /// - `rsync.c:951-983` - `flist_for_ndx()` prints `File-list index %d not
    ///   in %d - %d (%s) [%s]` and exits `RERR_PROTOCOL`.
    /// - `sender.c:552-558` - the gap resolves to `dir_flist->files[parent_ndx]`.
    pub(crate) fn flist_for_ndx(&self, wire_ndx: i32) -> io::Result<usize> {
        self.resolve_peer_ndx(wire_ndx, NdxSite::ReadNdxAndAttrs)
    }

    /// Resolves the NDX of a peer `MSG_SUCCESS` to the entry whose source it
    /// confirms, through the same gate as [`Self::flist_for_ndx`].
    ///
    /// # Errors
    ///
    /// A `RERR_PROTOCOL`-tagged error for an index no live sub-list owns, and
    /// for any gap slot: a success confirms a file, never a directory.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:409-411` - `flist_for_ndx(ndx, "successful_send")`, then
    ///   `if (ndx < flist->ndx_start) exit_cleanup(RERR_PROTOCOL)`.
    pub(crate) fn successful_send_ndx(&self, wire_ndx: i32) -> io::Result<usize> {
        self.resolve_peer_ndx(wire_ndx, NdxSite::SuccessfulSend)
    }

    /// The one gate every peer-supplied NDX passes; `site` is upstream's
    /// `fatal_error_loc` and decides what a gap slot means.
    ///
    /// Updates the `NDX_CONVERT_CALLS` / `NDX_CONVERT_CMPS` counters used
    /// for the INC_RECURSE diagnostics.
    fn resolve_peer_ndx(&self, wire_ndx: i32, site: NdxSite) -> io::Result<usize> {
        let map = &self.incremental.ndx_map;
        NDX_CONVERT_CALLS.fetch_add(1, Ordering::Relaxed);
        NDX_CONVERT_CMPS.fetch_add(partition_point_depth(map.len()), Ordering::Relaxed);
        let slot = map.resolve(wire_ndx, self.file_list.len()).map_err(
            |NdxOutOfRange { first, last }| {
                protocol::protocol_violation(format!(
                    "File-list index {wire_ndx} not in {first} - {last} ({}) [sender]",
                    site.name()
                ))
            },
        )?;
        match (slot, site) {
            (NdxSlot::Entry(flat), _) => {
                // upstream: options.c:2232-2237, flist.c:2707-2711, 3054-3057 -
                // when `--iconv` is active (`need_unsorted_flist = 1`), both sides
                // address `flist->files[]` in wire send order rather than sorted
                // order because converted names may sort differently on the peer.
                if self.config.connection.needs_unsorted_flist() {
                    let range = map.segment_range_for_flat(flat, self.file_list.len());
                    let wire_offset = flat - range.start;
                    Ok(self.send_order(range)[wire_offset])
                } else {
                    Ok(flat)
                }
            }
            (NdxSlot::Gap(Some(parent)), NdxSite::ReadNdxAndAttrs) => Ok(parent),
            // upstream: sender.c:561-563 and sender.c:418-419 exit without a
            // message of their own.
            (NdxSlot::Gap(None), NdxSite::ReadNdxAndAttrs)
            | (NdxSlot::Gap(_), NdxSite::SuccessfulSend) => Err(silent_protocol_exit()),
        }
    }

    /// Converts a flat file list array index to a wire NDX value.
    ///
    /// Updates the `NDX_CONVERT_CALLS` / `NDX_CONVERT_CMPS` counters used
    /// for the INC_RECURSE diagnostics.
    ///
    /// Only used in tests after the NDX echo-back fix - the transfer loop now
    /// preserves the original wire NDX instead of round-tripping through this
    /// function, which avoids corrupting INC_RECURSE gap NDX values.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2812` - `ndx = i + cur_flist->ndx_start`
    #[cfg(test)]
    pub(crate) fn flat_to_wire_ndx(&self, flat_idx: usize) -> i32 {
        let map = &self.incremental.ndx_map;
        NDX_CONVERT_CALLS.fetch_add(1, Ordering::Relaxed);
        NDX_CONVERT_CMPS.fetch_add(partition_point_depth(map.len()), Ordering::Relaxed);
        map.flat_to_wire(flat_idx)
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

    /// Returns the negotiated compatibility flags.
    ///
    /// Returns `None` for protocols < 30 or when compat exchange was skipped.
    /// The flags control protocol-specific behaviors like incremental recursion,
    /// checksum seed ordering, and file list encoding.
    pub const fn compat_flags(&self) -> Option<protocol::CompatibilityFlags> {
        self.compat_flags
    }

    /// Returns `true` when `INC_RECURSE` compat flag is negotiated.
    pub(crate) fn inc_recurse(&self) -> bool {
        self.compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::INC_RECURSE))
    }

    /// Returns `true` when the `OC_RSYNC_LAZY_FLIST` staging flag selects the
    /// lazy flist producer (upstream `flist.c:send_extra_file_list`). Default OFF;
    /// this oc-internal flag never changes a wire byte by itself, only which
    /// producer fills the INC_RECURSE segments. See
    /// `docs/design/lazy-sender-inc-recurse.md` section 8.
    pub(crate) fn lazy_flist(&self) -> bool {
        #[cfg(test)]
        if let Some(forced) = self.lazy_flist_override {
            return forced;
        }
        super::lazy_flist::lazy_flist_enabled()
    }

    /// Whether the lazy on-demand producer may build this transfer's
    /// flist, given the staging flag and the option set.
    ///
    /// The producer is engaged only where it is provably byte-neutral against
    /// the eager whole-tree walk. It requires INC_RECURSE (segmented sending),
    /// `-r` (something to recurse into) and a single source argument, and it
    /// bows out of the modes whose flist bytes depend on a *global* post-scan
    /// pass the incremental scan cannot reproduce entry-for-entry:
    ///
    /// - `--hard-links`: `assign_hardlink_indices` (hlink.c:match_hard_links)
    ///   assigns leader NDX values across the whole sorted list at once.
    /// - `--acls`: `collect_acl_id_mappings` (acls.c:820-826) builds the shared
    ///   ACL id-list from the whole file list before it is transmitted.
    /// - `--relative`: `send_implied_dirs` emits ancestor directories at mixed
    ///   depths, so the initial segment is not simply "one level per source".
    ///
    /// `--files-from` takes the separate
    /// [`build_file_list_with_base`](Self::build_file_list_with_base) path,
    /// which never calls this. Per-entry state (owner/group names, xattrs,
    /// times, perms) is resolved at `create_entry` time and is order-independent,
    /// so it needs no exclusion here.
    pub(crate) fn lazy_producer_eligible(&self, source_count: usize) -> bool {
        self.lazy_flist()
            && self.inc_recurse()
            && self.config.flags.recursive
            && source_count == 1
            && !self.config.flags.relative
            && !self.config.flags.hard_links
            && !self.config.flags.acls
    }

    /// Builds the display context for itemize time-position rendering.
    ///
    /// Captures `preserve_mtimes` (from `--times` flag) and `receiver_symlink_times`
    /// (the RECEIVER's advertised symlink-time capability, resolved once in
    /// [`Self::new`] per upstream compat.c:775-782) so `format_iflags` can
    /// correctly distinguish `t` from `T` at position 4.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:746-748` - symlink time: `T` when `!preserve_mtimes || !receiver_symlink_times`
    /// - `log.c:755-756` - non-symlink time: `T` when `!preserve_mtimes`
    pub(crate) fn itemize_context(&self) -> itemize::ItemizeContext {
        itemize::ItemizeContext {
            preserve_mtimes: self.config.flags.times,
            receiver_symlink_times: self.receiver_symlink_times,
        }
    }

    /// Creates a configured `FileListWriter` matching the current protocol and flags.
    /// Returns the `x`-modifier xattr-name filter that screens which of a
    /// source file's extended attributes are collected for the wire, or `None`
    /// when the transfer carries no such rules.
    ///
    /// # Upstream Reference
    ///
    /// Mirrors upstream's `saw_xattr_filter` gate in `rsync_xal_get()`
    /// (xattrs.c:262-264), which consults
    /// `name_is_excluded(name, NAME_IS_XATTR, ALL_FILTERS)`. Note that when
    /// this returns `Some`, upstream skips the namespace test entirely: the
    /// two branches at xattrs.c:262-269 are mutually exclusive.
    /// Only the xattr-collection path consults this.
    #[cfg(any(unix, windows))]
    pub(crate) fn xattr_name_filter(&self) -> Option<&::filters::FilterSet> {
        let global = self.filter_chain.global();
        global.has_xattr_rules().then_some(global)
    }

    pub(crate) fn build_flist_writer(&self) -> protocol::flist::FileListWriter {
        use crate::shared::ChecksumFactory;

        // upstream: acls.c:827 - ACL entry names are written only under
        // incremental recursion and when names (not numeric ids) are used.
        // Without inc_recurse the receiver remaps ACL ids through the id-list
        // (match_acl_ids), so no per-entry name is needed on the wire.
        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE));
        // upstream: acls.c:946 - `if (inc_recurse && !numeric_ids)`; per-entry
        // ACL names travel only when names are active (`numeric_ids == 0`).
        let acl_send_names = inc_recurse && self.config.flags.numeric_ids.is_off();

        let mut writer = if let Some(flags) = self.compat_flags {
            protocol::flist::FileListWriter::with_compat_flags(self.protocol, flags)
        } else {
            protocol::flist::FileListWriter::new(self.protocol)
        }
        .with_preserve_uid(self.config.flags.owner)
        .with_preserve_gid(self.config.flags.group)
        .with_preserve_links(self.config.flags.links)
        .with_preserve_devices(self.config.flags.devices)
        .with_preserve_specials(self.config.flags.specials)
        .with_preserve_hard_links(self.config.flags.hard_links)
        .with_preserve_atimes(self.config.flags.atimes)
        .with_preserve_crtimes(self.config.flags.crtimes)
        .with_preserve_acls(self.config.flags.acls)
        .with_acl_send_names(acl_send_names)
        // upstream: flist.c:710-711,716-717 - inline XMIT_*_NAME_FOLLOWS owner
        // names are emitted only under incremental recursion. Without it the
        // names travel solely in the trailing id-list (send_id_lists), so
        // gating inline emission on inc_recurse keeps the flist bytes identical
        // to upstream for non-incremental transfers.
        .with_name_follows(inc_recurse)
        .with_preserve_xattrs(self.config.flags.xattrs)
        .with_checksum_seed(self.checksum_seed);

        // upstream: flist.c - always_checksum includes per-file checksums in the file list
        if self.config.flags.checksum {
            let factory = ChecksumFactory::from_negotiation(
                self.negotiated_algorithms.as_ref(),
                self.protocol,
                self.checksum_seed,
                self.compat_flags.as_ref(),
            );
            writer = writer.with_always_checksum(factory.digest_length());
        }

        if let Some(ref converter) = self.config.connection.iconv {
            // upstream: compat.c:785-787 `sender_symlink_iconv = iconv_opt &&
            // (... CF_SYMLINK_ICONV)`. Symlink-target iconv is gated separately
            // from filename iconv: only transcode targets when the peer
            // negotiated CF_SYMLINK_ICONV. A proto-30 / pre-3.1 peer receives
            // raw local target bytes.
            let symlink_iconv = self
                .compat_flags
                .is_some_and(|f| f.contains(CompatibilityFlags::SYMLINK_ICONV));
            writer = writer
                .with_iconv(converter.clone())
                .with_symlink_iconv(symlink_iconv);
        }
        writer
    }

    /// Returns a reference to the filter chain for external use.
    ///
    /// The receiver may need the filter chain for deletion filtering.
    #[must_use]
    pub fn filter_chain(&self) -> &FilterChain {
        &self.filter_chain
    }

    /// Returns the generated file list.
    #[must_use]
    pub fn file_list(&self) -> &[FileEntry] {
        debug_assert_eq!(
            self.file_list.len(),
            self.source_bases.len(),
            "file_list and source_bases must be kept in sync"
        );
        self.file_list.as_slice()
    }

    /// Adds a file entry and its corresponding on-disk source path to the list.
    ///
    /// `full_path` is the exact path the walk recorded for the entry (used to
    /// open the source for delta generation). Rather than storing it verbatim,
    /// this derives and interns the source-directory base so that
    /// `base.join(entry.name())` reproduces `full_path` byte-for-byte (see
    /// [`reconstruct_source_path`](Self::reconstruct_source_path)). Entries from
    /// one source argument share a single base allocation.
    ///
    /// This method maintains the invariant that `file_list` and `source_bases`
    /// have the same length and corresponding entries at each index.
    pub(crate) fn push_file_item(&mut self, mut entry: FileEntry, full_path: PathBuf) {
        debug_assert_eq!(
            self.file_list.len(),
            self.source_bases.len(),
            "file_list and source_bases must be kept in sync before push"
        );
        let base = self.intern_source_base(&full_path, entry.path());
        self.intern_dirname(&mut entry);
        if self.rooted_names {
            entry.set_rooted(true);
        }
        self.file_list.push(entry);
        self.source_bases.push(base);
        if self.tracks_source_inodes() {
            self.source_inodes.push(fast_io::InodeId::default());
        }
    }

    /// Whether `--remove-source-files` needs to know which file each entry is.
    ///
    /// Never on Windows, where neither the listing nor the open reports one.
    pub(crate) const fn tracks_source_inodes(&self) -> bool {
        cfg!(unix) && self.config.flags.remove_source_files && !self.config.flags.dry_run
    }

    /// Records the file the entry just pushed was listed from.
    pub(crate) fn note_listed_source(&mut self, metadata: &fast_io::EntryMetadata) {
        if let Some(slot) = self.source_inodes.last_mut()
            && let Some(inode) = fast_io::InodeId::of_entry(metadata)
        {
            *slot = inode;
        }
    }

    /// Derives the source base for `full_path`/`name` and interns it against the
    /// one-entry cache, returning a shared `Arc<Path>`.
    fn intern_source_base(&mut self, full_path: &Path, name: &Path) -> Arc<Path> {
        let base = derive_source_base(full_path, name);
        match &self.last_source_base {
            Some(cached) if cached.as_ref() == base.as_path() => Arc::clone(cached),
            _ => {
                let arc: Arc<Path> = Arc::from(base.as_path());
                self.last_source_base = Some(Arc::clone(&arc));
                // upstream: flist.c:2929-2937 - the list build leaves the
                // sender in the last operand's directory. One that vanished
                // since its entry was read is reported by the request or
                // the removal that enters it again.
                #[cfg(unix)]
                let _ = self.enter_operand_dir(&arc);
                arc
            }
        }
    }

    /// Points `entry` at the shared `Arc<Path>` for its dirname when that
    /// dirname equals the previously pushed entry's.
    ///
    /// Replaces the pointer only. The dirname bytes are identical either way,
    /// so no comparison, encoding, or output can observe the difference; the
    /// per-entry allocation the constructor made is simply dropped.
    ///
    /// upstream: flist.c:1776-1786, flist.c:1912-1913 (`lastdir`).
    fn intern_dirname(&mut self, entry: &mut FileEntry) {
        match &self.last_dirname {
            Some(cached) if cached == entry.dirname() => {
                entry.set_dirname(Arc::clone(cached));
            }
            _ => {
                self.last_dirname = Some(Arc::clone(entry.dirname()));
            }
        }
    }

    /// Reconstructs the on-disk source path recorded for entry `ndx`.
    ///
    /// Inverts [`push_file_item`](Self::push_file_item): the returned path equals
    /// the `full_path` originally passed in, byte-for-byte, for every non-
    /// degenerate source (single or multiple positional args, `--files-from`
    /// `/./` anchors, daemon module roots, and arbitrarily nested names).
    pub(crate) fn reconstruct_source_path(&self, ndx: usize) -> PathBuf {
        join_source_path(&self.source_bases[ndx], self.file_list[ndx].path())
    }

    /// Renders entry `ndx` the way the sender's debug traces name it:
    /// `F_PATHNAME`, a slash, then the flist name, so the root entry reads
    /// `src/.` rather than `src`.
    ///
    /// upstream: sender.c:573-584 - `path = F_PATHNAME(file); slash = "/";`,
    /// both empty when the entry has no pathname.
    pub(crate) fn send_trace_name(&self, ndx: usize) -> String {
        let name = self.file_list[ndx].path().display();
        let base = self.shown_base(&self.source_bases[ndx]);
        let base = base.to_string_lossy();
        let base = base.trim_end_matches('/');
        if base.is_empty() {
            name.to_string()
        } else {
            format!("{base}/{name}")
        }
    }

    /// Announces the source map and the `match_sums()` entry for entry `ndx`,
    /// on the delta and the whole-file path alike.
    ///
    /// upstream: sender.c:771-780.
    pub(crate) fn trace_send_files_mapped(&self, ndx: usize, size: u64) {
        if logging::debug_gte(logging::DebugFlag::Deltasum, 2) {
            let name = self.send_trace_name(ndx);
            matching::trace_deltasum::trace_send_files_mapped(&name, size);
            matching::trace_deltasum::trace_calling_match_sums(&name);
        }
    }

    /// Builds the per-connection source-open policy the sender applies to
    /// every source file.
    ///
    /// Mirrors the branch upstream `sender.c` takes before reading a file:
    /// when `use_secure_symlinks` holds, confine the open beneath the module
    /// root; otherwise `do_open_checklinks` opens with `O_NOFOLLOW` unless
    /// `--copy-links` / `--copy-unsafe-links` follows the symlink.
    ///
    /// # Why the gate is `is_daemon_connection` alone
    ///
    /// Upstream's `use_secure_symlinks` condition is
    /// `am_daemon && (!am_chrooted || module_dirlen) && !symlink_optout_allowed()`,
    /// and `am_chrooted` is assigned in exactly ONE place: `clientserver.c:1055`, inside
    /// `rsync_module()`'s PER-MODULE `use chroot` handling. The daemon-level
    /// `daemon chroot` deliberately leaves it 0 - `clientserver.c:1478-1490`
    /// spells out why, since that chroot confines resolution to the daemon
    /// root, not to a module boundary, so modules sharing it stay
    /// distinguishable subtrees and the per-module defenses must keep firing.
    ///
    /// So for a daemon-chrooted oc (`accept_loop.rs` applies the global
    /// `daemon chroot`) this gate is exactly right: upstream is also still
    /// gated on. It diverges only when a per-module `use chroot` succeeds
    /// (`privilege.rs` `chroot_or_fallback`, reachable on the sync daemon
    /// path) and the module has no `/./` inner boundary (`module_dirlen` 0),
    /// where upstream sets `am_chrooted = 1` and stops confining while oc keeps
    /// confining. That is fail-safe - strictly more confinement,
    /// never less - and is tracked rather than silently relied on. Do NOT
    /// restate this as "oc never chroots": oc does chroot, by both routes.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:1093` - the `use_secure_symlinks` assignment
    /// - `clientserver.c:1055` - the only assignment of `am_chrooted`
    /// - `clientserver.c:1478-1490` - why the daemon chroot does not set it
    /// - `sender.c:651-709` - `sender_open_confined` vs `do_open_checklinks`
    pub(crate) fn source_open(&self) -> open_source::SourceOpen {
        let follow_symlinks = self.config.flags.copy_links || self.config.flags.copy_unsafe_links;
        let root = self
            .confined_source_root
            .get_or_init(|| {
                self.confine_root()
                    .map(|root| Arc::new(fast_io::ConfinedSourceRoot::new(root)))
            })
            .clone();
        // upstream: sender.c:694-702 - the pinned-root open applies only when
        // no symlink-following mode is set; those keep do_open_checklinks().
        let pinned_roots = (root.is_none() && !follow_symlinks && !self.config.flags.copy_dirlinks)
            .then(|| Arc::clone(&self.source_roots));
        let policy = open_source::SourceOpen::new(
            root,
            pinned_roots,
            follow_symlinks,
            self.config.write.open_noatime,
        );
        #[cfg(test)]
        let policy = policy.with_before_open(self.before_source_open);
        #[cfg(unix)]
        {
            policy.with_files_from(self.files_from_base.clone())
        }
        #[cfg(not(unix))]
        {
            policy
        }
    }

    /// Whether `--files-from` entries resolve through the ownership walk: a
    /// non-daemon sender with none of `--copy-links`, `--copy-unsafe-links`,
    /// `--copy-dirlinks` or the `--insecure-links` opt-out.
    ///
    /// upstream: `rsync-3.5.2/syscall.c:149-154` `filesfrom_owner_walk_active()`.
    #[cfg(unix)]
    pub(in crate::generator) fn filesfrom_owner_walk_active(&self) -> bool {
        let flags = &self.config.flags;
        self.config.connection.served_module_root().is_none()
            && !flags.copy_links
            && !flags.copy_unsafe_links
            && !flags.copy_dirlinks
            && !fast_io::confinement::session_optout_allowed()
    }

    /// Checks that the `--files-from` base can be entered, and holds it for the
    /// entries when the ownership walk is active.
    ///
    /// A daemon resolves the base through the confined walk first, so a module
    /// symlink that leads out of the module is refused with `ELOOP` and nothing
    /// about its target is reported. Any other sender enters it as it stands;
    /// under `--confine-root` each entry is then judged and refused.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/flist.c:2799-2803` - `change_dir(argv[0])`
    /// - `rsync-3.5.2/util1.c:1351-1470` `change_dir()` - the `am_daemon` arms,
    ///   and the plain `chdir()` of a sender
    ///
    /// # Errors
    ///
    /// The error `chdir` would report for the base.
    pub(in crate::generator) fn enter_files_from_base(&mut self, base: &Path) -> io::Result<()> {
        #[cfg(unix)]
        if self.config.connection.served_module_root().is_some() && self.confine_root().is_some() {
            fast_io::enter_confined_dir(base)?;
        }
        if let Some(error) = engine::local_copy::files_from_base_failure(base) {
            return Err(error);
        }
        #[cfg(unix)]
        self.hold_files_from_base(base)?;
        Ok(())
    }

    /// Holds the `--files-from` base, the source argument upstream's sender
    /// `chdir`s into before reading the list, while the walk is active.
    ///
    /// upstream: `rsync-3.5.2/flist.c:2799-2803` `change_dir(argv[0])`.
    ///
    /// # Errors
    ///
    /// The base cannot be opened; the list is then not walked at all rather
    /// than resolved by the path-following lookups the walk replaces.
    #[cfg(unix)]
    pub(in crate::generator) fn hold_files_from_base(&mut self, base: &Path) -> io::Result<()> {
        self.files_from_base = if self.filesfrom_owner_walk_active() {
            Some(Arc::new(fast_io::FilesFromBase::open(base)?))
        } else {
            None
        };
        Ok(())
    }

    /// The absolute directory every source-side path resolution is confined
    /// beneath, or `None` when this transfer applies no confinement.
    ///
    /// Sole owner of the confinement-root decision for the sender: the source
    /// open ([`Self::source_open`]) and the file-list symlink read
    /// ([`Self::read_source_link`]) must agree on the boundary, and one
    /// function answering for both is what makes that structural rather than
    /// coincidental.
    ///
    /// # Upstream Reference
    ///
    /// - `syscall.c:163` `confinement_root()` - `am_daemon ? module_dir :
    ///   confine_root`. The daemon arm wins unconditionally: its module
    ///   directory is already the boundary, and `--confine-root` arrives in a
    ///   peer-supplied argv where honouring it could only WIDEN the module
    ///   (`options.c:2391-2395` nulls it out for a daemon before it is read).
    pub(crate) fn confine_root(&self) -> Option<PathBuf> {
        confinement_root(&self.config.connection)
    }

    /// Reads a source symlink's target with the parent components resolved
    /// beneath [`Self::confine_root`].
    ///
    /// A plain `read_link` re-walks every parent component at call time, so a
    /// parent raced into a symlink pointing out of the module redirects the
    /// read and the *outside* link's target is what the sender records in the
    /// file list. Upstream closes that window by resolving the parent once -
    /// through `secure_relative_open()` in `change_dir()` for a named
    /// `dir/link` operand, or `secure_opendir()` for a directory scan - and
    /// then reading the leaf against the held fd. This is the same shape.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:470-480` `scan_readlink()` - `do_readlink_atfd(scan_dirfd,
    ///   basename)` when the leaf sits directly inside the scanned directory.
    /// - `flist.c:2256-2295` `secure_opendir()` - the confined open that
    ///   produces `scan_dirfd` for a daemon.
    /// - `util1.c:1313` `change_dir()` - the per-argument descent, confined
    ///   with `secure_relative_open()` for a non-chrooted daemon.
    ///
    /// The confined branch is Unix-only, matching
    /// [`SourceOpen::open`](crate::generator::open_source::SourceOpen::open):
    /// `fast_io` re-exports the confined helpers under `#[cfg(unix)]` because
    /// the walk is built on `openat`/`readlinkat`, and the oc daemon - the only
    /// producer of a module confinement root - is itself Unix-only. On non-Unix
    /// this is the plain `read_link` it has always been.
    pub(in crate::generator) fn read_source_link(&self, full_path: &Path) -> io::Result<PathBuf> {
        // upstream: flist.c:480-481 scan_readlink() - a list entry is read
        // through the ownership walk.
        #[cfg(unix)]
        if let Some(base) = self.files_from_base.as_deref() {
            return base.read_link(full_path);
        }
        #[cfg(unix)]
        if let Some(root) = self.confine_root() {
            // oc keeps absolute source paths, so the confinement-relative
            // component is the source path with the root stripped - the same
            // reconstruction `SourceOpen::open` performs.
            if let Ok(relative) = full_path.strip_prefix(&root) {
                return fast_io::read_link_confined(&root, relative);
            }
            // A source path outside the confinement root is not something a
            // legitimate daemon transfer produces. There is no hardened
            // readlink to fall back to, so this preserves the previous
            // behaviour rather than adding a defence - it is not one.
        }
        fast_io::read_link_target(full_path)
    }

    /// Returns the full source path for entry `ndx` for the `%f` out-format
    /// placeholder, mirroring upstream `log.c` `pathjoin(F_PATHNAME(file),
    /// f_name(file))`.
    ///
    /// `source_bases` is populated only by the sender's local walk
    /// ([`push_file_item`](Self::push_file_item)); on a pull the flist arrives over
    /// the wire and the array is empty, so this returns `None` and `%f` falls back
    /// to the transfer-relative name - matching upstream, where `%f` only joins
    /// `F_PATHNAME(file)` when `am_sender`.
    ///
    /// This is a literal component join, distinct from
    /// [`reconstruct_source_path`](Self::reconstruct_source_path): the latter
    /// collapses a `.` transfer-root name to the bare base so it opens the same
    /// inode, whereas upstream `%f` keeps the `.` (rendering `<base>/.`), so the
    /// join here must not special-case it.
    pub(crate) fn source_prefix_for(&self, ndx: usize) -> Option<PathBuf> {
        if ndx >= self.source_bases.len() {
            return None;
        }
        let mut path = self.shown_base(&self.source_bases[ndx]).into_owned();
        path.extend(self.file_list[ndx].path().components());
        Some(path)
    }

    /// Returns the flat indices of `range` in the order they are sent.
    ///
    /// Falls back to flat order when the range has no recorded send positions
    /// (a list that was never sorted by the build).
    pub(crate) fn send_order(&self, range: std::ops::Range<usize>) -> Vec<usize> {
        let start = range.start;
        let mut order: Vec<usize> = range.clone().collect();
        if let Some(positions) = self.send_positions.get(range) {
            order.sort_unstable_by_key(|&i| positions[i - start]);
        }
        order
    }

    /// Clears both the file list and the source-base array.
    ///
    /// This method maintains the invariant that both arrays are cleared together
    /// and resets the interning cache so a fresh build starts clean.
    pub(crate) fn clear_file_list(&mut self) {
        self.file_list = DualFileList::new();
        self.source_bases.clear();
        self.source_inodes.clear();
        self.send_positions.clear();
        self.last_source_base = None;
        self.last_dirname = None;
    }

    /// Determines if input multiplex should be activated based on mode and protocol.
    ///
    /// The activation threshold differs by mode:
    ///
    /// **Server mode** (daemon sender - `main.c:1306-1311` `start_server am_sender`):
    /// - For protocol >= 30, `need_messages_from_generator = 1` (compat.c:788)
    /// - `if (need_messages_from_generator) io_start_multiplex_in(f_in);`
    ///
    /// **Client mode** (client pushing to daemon - `main.c:1396-1397` `client_run am_sender`):
    /// - `if (protocol_version >= 31 || (!filesfrom_host && protocol_version >= 23))`
    /// - We don't support filesfrom, so this simplifies to >= 23
    ///
    /// **`--remove-source-files`** (`options.c:2252-2260`): the sender must
    /// receive `MSG_SUCCESS` before it may unlink a source, so upstream sets
    /// `need_messages_from_generator = 1` unconditionally when the flag is
    /// active, forcing input multiplex regardless of protocol version. Both
    /// peers share the option, so both force it and the stream stays in sync.
    #[must_use]
    pub(crate) const fn should_activate_input_multiplex(&self) -> bool {
        // upstream: options.c:2291-2299 - --remove-source-files always needs the
        // generator->sender message channel so MSG_SUCCESS can drive the
        // deferred unlink, independent of protocol version.
        if self.config.flags.remove_source_files {
            return true;
        }
        if self.config.connection.client_mode {
            // Client mode: >= 23 (upstream main.c:1325-1326, no filesfrom)
            self.protocol.supports_multiplex_io()
        } else {
            // Server mode: >= 30 (need_messages_from_generator)
            self.protocol.supports_generator_messages()
        }
    }

    /// Adds an I/O error flag to the accumulated error state.
    ///
    /// Use constants from [`io_error_flags`] module (IOERR_GENERAL, IOERR_VANISHED, etc.).
    ///
    /// # Example
    ///
    /// ```ignore
    /// ctx.add_io_error(io_error_flags::IOERR_GENERAL);
    /// ```
    pub fn add_io_error(&mut self, flag: i32) {
        self.io_error |= flag;
    }

    /// Records an I/O error, distinguishing between vanished files and general errors.
    ///
    /// This is a convenience wrapper around [`Self::add_io_error`] that maps
    /// `NotFound` errors to `IOERR_VANISHED` and all other errors to `IOERR_GENERAL`.
    ///
    /// # Upstream Reference
    ///
    /// Mirrors upstream rsync's error handling where ENOENT indicates a vanished
    /// file (race condition during scan) vs other I/O errors.
    pub(crate) fn record_io_error(&mut self, error: &std::io::Error) {
        if error.kind() == std::io::ErrorKind::NotFound {
            self.add_io_error(io_error_flags::IOERR_VANISHED);
        } else {
            self.add_io_error(io_error_flags::IOERR_GENERAL);
        }
    }

    /// Queues a file-list-walk diagnostic for delivery by
    /// [`flush_flist_diagnostics`](Self::flush_flist_diagnostics).
    ///
    /// The walk cannot reach the transfer writer, so writing here instead of to
    /// stderr is what lets a daemon or SSH server forward the line to the
    /// client the way upstream's `rwrite()` does. `text` must carry its
    /// trailing newline.
    pub(crate) fn queue_flist_diagnostic(
        &mut self,
        kind: super::protocol_io::SenderDiagnostic,
        text: String,
    ) {
        self.pending_flist_diagnostics.push((kind, text));
    }

    /// Returns the current I/O error flags.
    #[must_use]
    pub const fn io_error(&self) -> i32 {
        self.io_error
    }

    /// Returns whether any `FERROR_XFER` diagnostic has been seen.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:337-338` - `case FERROR_XFER: got_xfer_error = 1;`
    #[must_use]
    pub const fn got_xfer_error(&self) -> bool {
        self.got_xfer_error
    }

    /// Returns the checksum algorithm to use for file transfer checksums.
    ///
    /// The algorithm depends on negotiation and protocol version:
    /// - Protocol 30+ with negotiation: uses negotiated algorithm
    /// - Protocol 30+ without negotiation: MD5 (16 bytes)
    /// - Protocol < 30: MD4 (16 bytes)
    #[must_use]
    pub(crate) const fn get_checksum_algorithm(&self) -> protocol::ChecksumAlgorithm {
        if let Some(negotiated) = &self.negotiated_algorithms {
            negotiated.checksum
        } else if self.protocol.uses_varint_encoding() {
            protocol::ChecksumAlgorithm::MD5
        } else {
            protocol::ChecksumAlgorithm::MD4
        }
    }

    /// Opens the delta path's source once and resolves its send length.
    ///
    /// The one descriptor serves the whole file: the block scan (or the
    /// parallel scan's map) and the matched-block re-reads that feed the file
    /// checksum and the compressor dictionary. A source renamed or replaced
    /// after the open therefore cannot mix a second inode into one token
    /// stream. The length is the fstat'd size, with the same device guard and
    /// fatal fstat failure as [`Self::open_source_unbuffered`].
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:656-745` - one open, `do_fstat` and the `IS_DEVICE` guard,
    ///   then `map_file(fd, st.st_size, ...)` at `sender.c:759` feeds
    ///   `match_sums()` and the whole-file sum alike.
    pub(crate) fn open_delta_source(
        &self,
        path: &std::path::Path,
    ) -> std::io::Result<(std::fs::File, OpenedSource)> {
        let mut file = self.source_open().open(path)?;
        let opened = self.fstat_source_guard(&mut file)?;
        Ok((file, opened))
    }

    /// Opens a whole-file or append source once and resolves its send length.
    ///
    /// The source is opened through the sender's open policy (confined,
    /// `O_NOFOLLOW`, or following symlinks under `-L`) and fstat'ed with
    /// [`Self::fstat_source_guard`]: a device without `--copy-devices` and a
    /// failed fstat abort the transfer, and the length is the fstat'd size.
    /// The raw `File` is returned unbuffered because its caller
    /// (`stream_whole_file_transfer`, with its 256 KB staging buffer and
    /// `read_exact` calls) manages its own read buffer.
    ///
    /// On Windows a file of 1 MB or more is read through the IOCP overlapped
    /// reader, which needs its own overlapped handle and so opens the path
    /// itself; Windows has no device sources to guard against and no
    /// `O_NOFOLLOW` policy to bypass.
    ///
    /// # NSV-1
    ///
    /// Returns the concrete source `RawFd` alongside the reader (Unix only);
    /// the IOCP reader owns its handle, so that arm yields `None`. The fd is
    /// purely informational here - the byte stream is identical.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:656-745` - one open, `do_fstat`, the `IS_DEVICE` guard and
    ///   `get_device_size`, then reads of `st.st_size` bytes.
    pub(crate) fn open_source_unbuffered(
        &self,
        path: &std::path::Path,
        file_size: u64,
    ) -> std::io::Result<(Box<dyn std::io::Read>, Option<SourceFd>, OpenedSource)> {
        #[cfg(target_os = "windows")]
        {
            // 1 MB threshold: completion-port setup has fixed overhead that
            // only pays off for larger reads.
            const IOCP_READ_THRESHOLD: u64 = 1024 * 1024;
            if !self.config.write.open_noatime
                && file_size >= IOCP_READ_THRESHOLD
                && self.config.write.io_uring_policy != fast_io::IoUringPolicy::Disabled
                && let Ok(r) = fast_io::iocp_reader_from_path(path, fast_io::IocpPolicy::Auto)
            {
                let opened = OpenedSource {
                    size: file_size,
                    inode: None,
                };
                return Ok((Box::new(r), None, opened));
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = file_size;

        let mut f = self.source_open().open(path)?;
        let opened = self.fstat_source_guard(&mut f)?;
        #[cfg(unix)]
        let src_fd = Some(std::os::fd::AsRawFd::as_raw_fd(&f));
        #[cfg(not(unix))]
        let src_fd = None;
        Ok((Box::new(f), src_fd, opened))
    }

    /// Fstats the opened source fd, enforces the sender's device guard, and
    /// resolves the effective source length.
    ///
    /// `File::metadata` performs the `fstat(2)` on the already-open fd using a
    /// safe std API (no `unsafe` in this crate). A block/char device opened
    /// without `--copy-devices` aborts the transfer with `RERR_PROTOCOL`; a
    /// 0-length device with `--copy-devices` has its real size resolved by
    /// seeking to the end. Every other source reports its fstat length.
    ///
    /// A failed `File::metadata` (the `fstat(2)` on the just-opened fd) is fatal
    /// and tagged as a [`SenderFstatError`]: upstream aborts the whole transfer
    /// with `exit_cleanup(RERR_FILEIO)`, never the per-file `MSG_NO_SEND` skip
    /// used for an *open* failure. The transfer loop routes a tagged error to a
    /// fatal return, and its [`std::io::ErrorKind::Other`] maps to `RERR_FILEIO`
    /// (11) via the core exit-code mapper's catch-all.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:729-745` - `do_fstat` (exit `RERR_FILEIO` on failure),
    ///   `IS_DEVICE(st.st_mode)` guard (`RERR_PROTOCOL`), and
    ///   `st.st_size = get_device_size(fd, fname)` for a 0-length device.
    fn fstat_source_guard(&self, file: &mut std::fs::File) -> std::io::Result<OpenedSource> {
        // upstream: sender.c do_fstat - `if (do_fstat(fd, &st) != 0) { io_error
        // |= IOERR_GENERAL; rsyserr(FERROR_XFER, errno, "fstat failed"); ...
        // exit_cleanup(RERR_FILEIO); }`. A do_fstat failure aborts fatally, so
        // the metadata() error is tagged rather than propagated as a plain open
        // failure the sender would skip with MSG_NO_SEND.
        let metadata = file.metadata().map_err(|e| sender_fstat_error(&e))?;
        #[cfg(unix)]
        let size = match source_device_guard(&metadata, self.config.flags.copy_devices)? {
            Some(size) => size,
            // upstream: sender.c:753 - st.st_size = get_device_size(fd, fname).
            None => get_device_size(file)?,
        };
        #[cfg(not(unix))]
        let size = metadata.len();
        Ok(OpenedSource {
            size,
            inode: fast_io::InodeId::of(&metadata),
        })
    }

    /// Returns the upstream `missing_args` mode for ENOENT handling.
    ///
    /// Maps the two boolean flags to the upstream integer convention:
    /// - `0` (default): emit `link_stat ... failed` warning, set IOERR_GENERAL
    /// - `1` (`--ignore-missing-args`): silently skip the entry
    /// - `2` (`--delete-missing-args`): emit mode-0 sentinel for receiver deletion
    ///
    /// `delete_missing_args` takes precedence when both are set.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:send_file_list()` - `missing_args` variable (0/1/2)
    pub(crate) fn missing_args_mode(&self) -> u8 {
        if self.config.file_selection.delete_missing_args {
            2
        } else {
            u8::from(self.config.file_selection.ignore_missing_args)
        }
    }

    /// Reclaims heap data from the oldest unreclaimed INC_RECURSE segment.
    ///
    /// Frees PathBuf, dirname Arc, and extras Box allocations for all entries
    /// in the segment while keeping entries in place so NDX-based indexing
    /// remains valid. Advances `first_segment_idx` to the next segment.
    ///
    /// No-op when there is only one segment remaining (the current segment
    /// must not be reclaimed while the transfer loop may still access it)
    /// or when all segments have already been reclaimed.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3223 flist_free()` - frees completed file list segments
    /// - `sender.c:533` - `flist_free(first_flist)` in sender transfer loop
    pub(crate) fn reclaim_oldest_segment(&mut self) {
        let Some((start, end)) = self.incremental.ndx_map.reclaimable_range() else {
            return;
        };
        let first = self.incremental.ndx_map.first_live();

        logging::debug_log!(
            Pipeline,
            2,
            "reclaiming segment {} entries [{start}..{end})",
            first
        );

        self.file_list.reclaim_segment(start, end);
        // Also reclaim the parallel source_bases entries of everything the
        // file list just reclaimed. Point them at a single shared empty Arc so
        // dropping the reclaimed slots releases the last reference to the
        // segment's source base(s). Directories keep theirs, as they keep
        // their entries.
        let empty: Arc<Path> = Arc::from(Path::new(""));
        for idx in start..end {
            if !self.file_list[idx].is_dir() {
                self.source_bases[idx] = Arc::clone(&empty);
            }
        }
        self.incremental.ndx_map.advance_reclaimed();
    }
}

/// What the `fstat` of an opened source reported.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpenedSource {
    /// The number of bytes to send.
    pub(crate) size: u64,
    /// The file that was opened; `None` where the platform reports none.
    pub(crate) inode: Option<fast_io::InodeId>,
}

/// Records in `inodes` the file that was opened to send entry `ndx`. Takes the
/// column alone: the send loop holds the entry borrowed from the file list.
pub(crate) fn note_opened_source(
    inodes: &mut [fast_io::InodeId],
    ndx: usize,
    opened: Option<fast_io::InodeId>,
) {
    if let Some(slot) = inodes.get_mut(ndx)
        && let Some(inode) = opened
    {
        *slot = inode;
    }
}

/// Applies the order a sort gave the list from `start` to the parallel
/// `inodes`: `positions` holds the old offset of each entry now there.
pub(crate) fn reorder_source_inodes(
    inodes: &mut Vec<fast_io::InodeId>,
    start: usize,
    positions: &[u32],
) {
    if inodes.is_empty() {
        return;
    }
    let unsorted = inodes.split_off(start);
    inodes.extend(positions.iter().map(|&old| unsorted[old as usize]));
}

/// Joins an interned source base with an entry's relative name to reproduce the
/// on-disk path the walk recorded.
///
/// The `.` transfer-root entry stores its full directory path as the base (its
/// relative name is `.`), so it is returned unchanged rather than gaining a
/// trailing `/.`. Every other entry pushes the name's *components* onto the
/// base, so the platform separator is used uniformly: the wire name is
/// `/`-separated even on Windows (the flist sorts on `/`), while the base
/// carries native separators. Extending by component - never concatenating raw
/// path strings - keeps the result natively separated on every platform and
/// avoids any `/`-vs-`\` byte surgery.
pub(in crate::generator) fn join_source_path(base: &Path, name: &Path) -> PathBuf {
    if name == Path::new(".") {
        return base.to_path_buf();
    }
    #[cfg(windows)]
    if let Some(path) = join_literally(base, name) {
        return path;
    }
    let mut path = base.to_path_buf();
    path.extend(name.components());
    path
}

/// The join for a literal base, which `push` rebuilds for every component, and
/// for a name with a drive, which replaces the base.
#[cfg(windows)]
fn join_literally(base: &Path, name: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let prefix = |path: &Path| match path.components().next() {
        Some(Component::Prefix(prefix)) => Some(prefix.kind().is_verbatim()),
        _ => None,
    };
    match prefix(base) {
        _ if prefix(name).is_some() => Some(fast_io::literal_path(name).ok()?.into_owned()),
        Some(true) => Some(base.join(name)),
        _ => None,
    }
}

/// Inner marker identifying an [`std::io::Error`] as a fatal sender fstat
/// failure - the `fstat(2)` on the just-opened source fd itself failing.
///
/// Upstream's `send_files` fstats the fd and, on failure, calls
/// `exit_cleanup(RERR_FILEIO)`: a fatal abort (exit 11), not the per-file
/// `MSG_NO_SEND` skip used for an *open* failure. oc reaches the same
/// classification by tagging the `File::metadata` error with this marker so the
/// transfer loop routes it to a fatal return instead of
/// [`GeneratorContext::record_open_failure`], while its
/// [`std::io::ErrorKind::Other`] maps to `RERR_FILEIO` via the core exit-code
/// mapper's catch-all arm (an untagged errno such as `EACCES` would otherwise
/// mis-map to `RERR_FILESELECT`).
///
/// # Upstream Reference
///
/// - `sender.c` `do_fstat` - `if (do_fstat(fd, &st) != 0) { io_error |=
///   IOERR_GENERAL; rsyserr(FERROR_XFER, errno, "fstat failed"); free_sums(s);
///   close(fd); exit_cleanup(RERR_FILEIO); }`.
#[derive(Debug)]
pub(crate) struct SenderFstatError(String);

impl std::fmt::Display for SenderFstatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SenderFstatError {}

/// Wraps a failed source-fd `fstat` (`File::metadata`) as a fatal `RERR_FILEIO`
/// abort tagged with [`SenderFstatError`].
///
/// The message mirrors upstream's `rsyserr(FERROR_XFER, errno, "fstat failed")`
/// and carries oc's location + `[sender]` role trailer. The error's
/// [`std::io::ErrorKind::Other`] pins the exit-code mapping to `RERR_FILEIO`
/// regardless of the underlying errno.
///
/// # Upstream Reference
///
/// - `sender.c` `do_fstat` - `exit_cleanup(RERR_FILEIO)` on `do_fstat` failure.
pub(crate) fn sender_fstat_error(source: &std::io::Error) -> std::io::Error {
    std::io::Error::other(SenderFstatError(format!(
        "fstat failed: {source} {}{}",
        crate::role_trailer::error_location!(),
        crate::role_trailer::sender()
    )))
}

/// Applies the sender's device guard to an fstat'd source and reports the
/// size to use.
///
/// Returns `Ok(Some(len))` for a normal source or a non-empty device (use the
/// fstat length), `Ok(None)` for a 0-length device whose real size must be
/// resolved with [`get_device_size`], and `Err(_)` (a tagged
/// [`protocol::ProtocolViolation`]) when a device is opened without
/// `--copy-devices`.
///
/// # Upstream Reference
///
/// - `sender.c:732-746` - `if (IS_DEVICE(st.st_mode)) { if (!copy_devices) ...
///   exit_cleanup(RERR_PROTOCOL); if (st.st_size == 0) st.st_size =
///   get_device_size(fd, fname); }`.
#[cfg(unix)]
fn source_device_guard(
    metadata: &std::fs::Metadata,
    copy_devices: bool,
) -> std::io::Result<Option<u64>> {
    use std::os::unix::fs::FileTypeExt;
    let file_type = metadata.file_type();
    if file_type.is_block_device() || file_type.is_char_device() {
        if !copy_devices {
            // upstream: sender.c:749-751 - rprintf(FERROR, "attempt to copy
            // device contents without --copy-devices\n") + exit_cleanup(RERR_PROTOCOL).
            return Err(protocol::protocol_violation(
                "attempt to copy device contents without --copy-devices",
            ));
        }
        if metadata.len() == 0 {
            return Ok(None);
        }
    }
    Ok(Some(metadata.len()))
}

/// Resolves a device's readable size by seeking to its end, then rewinds the
/// fd so the subsequent read streams from offset 0.
///
/// # Upstream Reference
///
/// - `flist.c:1775 get_device_size` - `lseek(fd, 0, SEEK_END)` yields the
///   size; `lseek(fd, 0, SEEK_SET)` rewinds. A seek failure logs and returns
///   `0` upstream, so the transfer degrades to an empty stream rather than
///   aborting; the rewind failure is likewise non-fatal.
#[cfg(unix)]
fn get_device_size(file: &mut std::fs::File) -> std::io::Result<u64> {
    use std::io::{Seek, SeekFrom};
    let size = file.seek(SeekFrom::End(0)).unwrap_or(0);
    let _ = file.seek(SeekFrom::Start(0));
    Ok(size)
}

/// Derives the interned base for a `(full_path, name)` pair such that
/// <code>[join_source_path](base, name)</code> reproduces `full_path`.
///
/// The base is `full_path` with the `name`'s components stripped from its tail -
/// the constant source-argument directory shared by every entry of a source.
/// [`Path::ends_with`] compares whole path components, so a `/`-separated wire
/// name matches a natively separated on-disk path on any platform; the strip is
/// done entirely through [`std::path::Components`], never through byte or string
/// suffix operations (which would mis-handle `/` vs `\` on Windows). For a
/// degenerate operand whose recorded name is not a component suffix of the
/// on-disk path (e.g. a trailing-slash source that resolved to a non-directory),
/// the parent directory is used instead - reconstruction then opens the same
/// inode, matching the pre-existing behaviour for such malformed operands.
fn derive_source_base(full: &Path, name: &Path) -> PathBuf {
    if name == Path::new(".") {
        return full.to_path_buf();
    }
    if full.ends_with(name) {
        let keep = full.components().count() - name.components().count();
        return full.components().take(keep).collect();
    }
    full.parent()
        .map_or_else(|| full.to_path_buf(), Path::to_path_buf)
}

#[cfg(all(test, unix))]
mod source_base_tests {
    //! Round-trip proof that interning a source base and reconstructing
    //! `base.join(name)` reproduces the exact on-disk path the walk recorded,
    //! for every case that made naive "reconstruct from entry alone" fail:
    //! multiple positional sources with distinct bases, `--files-from` `/./`
    //! anchors, daemon module roots, and arbitrarily nested names. Unix-gated
    //! so the byte-for-byte assertions use forward-slash literals; the derive
    //! itself is separator-agnostic (it strips/re-joins native components).
    use super::{derive_source_base, join_source_path};
    use std::path::Path;

    fn round_trips(full: &str, name: &str) {
        let full_p = Path::new(full);
        let base = derive_source_base(full_p, Path::new(name));
        let rebuilt = join_source_path(&base, Path::new(name));
        assert_eq!(
            rebuilt.as_os_str().as_encoded_bytes(),
            full_p.as_os_str().as_encoded_bytes(),
            "reconstructed path for name {name:?} under {full:?} diverged: got {rebuilt:?}"
        );
    }

    #[test]
    fn single_source_nested_names_round_trip() {
        // rsync /srv/data/ dst : one base, arbitrarily nested wire names.
        round_trips("/srv/data/file.txt", "file.txt");
        round_trips("/srv/data/sub/file.txt", "sub/file.txt");
        round_trips("/srv/data/a/b/c/d/e.bin", "a/b/c/d/e.bin");
    }

    #[test]
    fn multi_source_distinct_bases_round_trip() {
        // rsync /a/foo /b/bar dst : each positional keeps its own base, and the
        // wire name (basename) alone cannot recover it - the stored base must.
        round_trips("/a/foo", "foo");
        round_trips("/b/bar", "bar");
        // Two sources whose basenames collide but live under different bases.
        round_trips("/one/data/x/y", "x/y");
        round_trips("/two/data/x/y", "x/y");
    }

    #[test]
    fn files_from_dot_anchor_round_trip() {
        // --files-from with `from/./dir/sub` : base is everything before /./,
        // the wire name is everything after.
        round_trips("/export/from/dir/sub", "dir/sub");
        round_trips("/export/from/dir/sub/leaf.dat", "dir/sub/leaf.dat");
    }

    #[test]
    fn absolute_and_bare_bases_round_trip() {
        // Absolute source with `/` base (receiver strips the leading slash).
        round_trips("/foo/bar", "foo/bar");
        // Bare relative basename: empty base, name == full.
        round_trips("file", "file");
        round_trips("rel/dir/file", "rel/dir/file");
    }

    #[test]
    fn dot_transfer_root_entry_round_trips() {
        // The "." transfer-root entry stores its full directory as the base and
        // must not gain a trailing "/.".
        let base = derive_source_base(Path::new("/srv/data"), Path::new("."));
        assert_eq!(base, Path::new("/srv/data"));
        assert_eq!(
            join_source_path(&base, Path::new(".")),
            Path::new("/srv/data")
        );
    }

    #[test]
    fn same_base_derives_identical_value_for_sharing() {
        // Every entry of one source derives the identical base value, which is
        // what lets the one-entry interning cache collapse them onto a single
        // Arc allocation.
        let a = derive_source_base(Path::new("/srv/data/x/y"), Path::new("x/y"));
        let b = derive_source_base(Path::new("/srv/data/z"), Path::new("z"));
        let c = derive_source_base(
            Path::new("/srv/data/deep/nested/f"),
            Path::new("deep/nested/f"),
        );
        assert_eq!(a, Path::new("/srv/data"));
        assert_eq!(a, b);
        assert_eq!(b, c);
    }

    #[test]
    fn degenerate_trailing_slash_file_reconstructs_same_inode() {
        // A trailing-slash source that resolved to a non-directory: the trailing
        // slash sits after the name and is dropped by component handling, so the
        // reconstruction loses it but opens the same inode.
        let base = derive_source_base(Path::new("/srv/mod/file/"), Path::new("file"));
        assert_eq!(base, Path::new("/srv/mod"));
        assert_eq!(
            join_source_path(&base, Path::new("file")),
            Path::new("/srv/mod/file")
        );
    }
}

#[cfg(all(test, windows))]
mod source_base_windows_tests {
    //! Windows regression coverage: the wire name is `/`-separated (the flist
    //! sorts on `/`) while the on-disk path uses `\`. A byte- or string-based
    //! suffix strip mis-derives the base here, so this must run in Windows CI.
    use super::{derive_source_base, join_source_path};
    use std::path::{Path, PathBuf};

    #[test]
    fn forward_slash_wire_name_over_backslash_path_round_trips() {
        // Exact shape of the failing push: name `dir/file`, on-disk `C:\src\dir\file`.
        let full = Path::new(r"C:\src\dir\file");
        let name = Path::new("dir/file");
        let base = derive_source_base(full, name);
        assert_eq!(base, Path::new(r"C:\src"));
        let rebuilt = join_source_path(&base, name);
        // Reconstructed natively and byte-for-byte equal to the original path.
        assert_eq!(rebuilt, PathBuf::from(r"C:\src\dir\file"));
        assert_eq!(
            rebuilt.as_os_str().as_encoded_bytes(),
            full.as_os_str().as_encoded_bytes(),
        );
    }

    #[test]
    fn deep_forward_slash_name_round_trips() {
        let full = Path::new(r"C:\a\b\c\d\e.bin");
        let name = Path::new("b/c/d/e.bin");
        let base = derive_source_base(full, name);
        assert_eq!(base, Path::new(r"C:\a"));
        assert_eq!(
            join_source_path(&base, name),
            PathBuf::from(r"C:\a\b\c\d\e.bin"),
        );
    }

    #[test]
    fn top_level_backslash_name_round_trips() {
        // A top-level entry: on-disk `\` name, wire `/` (single component here).
        let full = Path::new(r"C:\srv\module\foo");
        let name = Path::new("foo");
        let base = derive_source_base(full, name);
        assert_eq!(base, Path::new(r"C:\srv\module"));
        assert_eq!(
            join_source_path(&base, name),
            PathBuf::from(r"C:\srv\module\foo"),
        );
    }
}

#[cfg(all(test, unix))]
mod device_guard_tests {
    //! Sender device guard (`sender.c:732-746`): a device source without
    //! `--copy-devices` must abort with `RERR_PROTOCOL`, a device with
    //! `--copy-devices` defers to `get_device_size`, and a regular file
    //! reports its fstat length.
    use super::source_device_guard;

    /// WHY: without `--copy-devices` upstream refuses to stream device
    /// contents and `exit_cleanup(RERR_PROTOCOL)`. The guard must surface a
    /// `ProtocolViolation` so the core mapper returns exit 2, not a silent
    /// device read.
    #[test]
    fn char_device_without_copy_devices_is_refused() {
        let metadata = std::fs::metadata("/dev/null").expect("/dev/null present");
        assert!(
            metadata.file_type_is_device(),
            "/dev/null must be a character device for this test to mean anything"
        );
        let err = source_device_guard(&metadata, false)
            .expect_err("a device without --copy-devices must abort");
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "the device guard must raise a ProtocolViolation (RERR_PROTOCOL), got: {err}"
        );
    }

    /// With `--copy-devices` a 0-length device defers size resolution to
    /// `get_device_size` (upstream `sender.c:753`), signalled by `Ok(None)`.
    #[test]
    fn char_device_with_copy_devices_defers_size_resolution() {
        let metadata = std::fs::metadata("/dev/null").expect("/dev/null present");
        assert_eq!(source_device_guard(&metadata, true).unwrap(), None);
    }

    /// A regular file reports its fstat length regardless of `--copy-devices`.
    #[test]
    fn regular_file_reports_fstat_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"12345").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(source_device_guard(&metadata, false).unwrap(), Some(5));
    }

    /// Local extension trait so the test can assert `/dev/null` really is a
    /// device without importing `FileTypeExt` at module scope.
    trait FileTypeIsDevice {
        fn file_type_is_device(&self) -> bool;
    }
    impl FileTypeIsDevice for std::fs::Metadata {
        fn file_type_is_device(&self) -> bool {
            use std::os::unix::fs::FileTypeExt;
            let ft = self.file_type();
            ft.is_block_device() || ft.is_char_device()
        }
    }
}

/// The root an operator- or peer-supplied source path must stay under, or
/// `None` when this session confines nothing.
///
/// Upstream's opt-out is not a relaxation of the *ownership* rule inside the
/// walk - it replaces the confined walk with a legacy `open()` outright, before
/// any root is consulted. Answering it here rather than at each gate is what
/// keeps [`GeneratorContext::source_open`] and
/// [`GeneratorContext::read_source_link`] agreeing on the boundary.
///
/// For a daemon the opt-out is the served module's `insecure links = yes`; a
/// peer-supplied `--insecure-links` is structurally unable to reach it.
///
/// # Upstream Reference
///
/// - `syscall.c:381-383` - `ona_open()` returns `open(path, flags, mode)` when
///   `symlink_optout_allowed()`, above every use of `confinement_root()`.
/// - `syscall.c:163-173` - `confinement_root()` - `am_daemon ? module_dir :
///   confine_root`. The daemon arm wins unconditionally: its module directory
///   is already the boundary, and `--confine-root` arrives in a peer-supplied
///   argv where honouring it could only WIDEN the module
///   (`options.c:2400-2404` nulls it out for a daemon before it is read).
/// - `syscall.c:167-171` - `symlink_optout_allowed()`.
fn confinement_root(connection: &crate::config::ConnectionConfig) -> Option<PathBuf> {
    // The opt-out is read on the SAME axis as the root, because upstream's two
    // arms read disjoint state: a daemon consults `lp_insecure_links(module_id)`
    // and a non-daemon consults the `insecure_links` flag. Splitting them - a
    // per-connection root but a process-global opt-out - is what let a
    // concurrent connection answer this question for a module that never opted
    // out, since oc serves connections on worker threads of one process rather
    // than forking as upstream does.
    if connection.is_daemon_connection {
        if connection.daemon_insecure_links {
            return None;
        }
        return connection.daemon_module_root.clone();
    }
    if fast_io::confinement::session_optout_allowed() {
        return None;
    }
    connection.confine_root.clone()
}

/// A bare `exit_cleanup(RERR_PROTOCOL)`: the run ends on the standard exit
/// line alone, whose text is upstream's name for the code (log.c:90).
fn silent_protocol_exit() -> io::Error {
    protocol::bare_protocol_exit()
}

/// Where a peer-supplied NDX is read, which decides what a gap slot means.
///
/// upstream passes the same site to `flist_for_ndx()` as its
/// `fatal_error_loc` (`rsync.c:951`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NdxSite {
    /// An item request: a gap names its list's directory (`sender.c:552-558`).
    ReadNdxAndAttrs,
    /// A `MSG_SUCCESS` confirmation: a gap is refused (`sender.c:410-411`).
    SuccessfulSend,
}

impl NdxSite {
    /// The site name upstream prints in the refusal.
    const fn name(self) -> &'static str {
        match self {
            Self::ReadNdxAndAttrs => "read_ndx_and_attrs",
            Self::SuccessfulSend => "successful_send",
        }
    }
}

#[cfg(test)]
mod confinement_root_tests {
    use super::confinement_root;
    use crate::config::ConnectionConfig;
    use fast_io::confinement::{
        LocalInsecureLinks, ModuleInsecureLinks, ModuleState, install_daemon_session,
        install_local_session,
    };
    use std::path::PathBuf;

    /// A daemon connection serving `root`, carrying its OWN module's opt-out.
    ///
    /// The opt-out is a field rather than an ambient global because oc serves
    /// concurrent connections on worker threads of one process; see
    /// `ConnectionConfig::daemon_insecure_links`.
    fn daemon_serving_with_optout(root: &str, insecure_links: bool) -> ConnectionConfig {
        ConnectionConfig {
            is_daemon_connection: true,
            daemon_module_root: Some(PathBuf::from(root)),
            daemon_insecure_links: insecure_links,
            ..Default::default()
        }
    }

    fn daemon_serving(root: &str) -> ConnectionConfig {
        daemon_serving_with_optout(root, false)
    }

    fn serve_module(insecure_links: bool) {
        install_daemon_session(ModuleState {
            root: Some(PathBuf::from("/srv/mod")),
            chrooted: false,
            // Upstream's `module_id >= 0`: the opt-out is unreachable before a
            // module has been selected.
            selected: true,
            insecure_links: ModuleInsecureLinks::from_module_config(insecure_links),
        });
    }

    /// `insecure links = yes` must reach the SENDER's confinement root, not
    /// only the ownership walk inside it. Upstream short-circuits `ona_open()`
    /// before `confinement_root()` is ever consulted, so an admin opting a
    /// module out gets the legacy follow-any-symlink open back.
    #[test]
    fn module_optout_releases_the_daemon_confinement_root() {
        serve_module(true);
        assert_eq!(
            confinement_root(&daemon_serving_with_optout("/srv/mod", true)),
            None,
            "`insecure links = yes` must release the sender's confinement root"
        );
    }

    /// The race, at unit scale: another connection published `insecure links =
    /// yes` into the process-global, but THIS connection's module never opted
    /// out, so its root must survive.
    ///
    /// Upstream can read that answer from a global because it forks a child per
    /// connection; oc serves connections on worker threads of one process, so
    /// the global names whichever module published last. Measured end to end,
    /// reading it here leaked a module out of its own root in 47 of 80
    /// concurrent rounds (`tests/daemon_concurrent_module_confinement.rs`).
    #[test]
    fn another_connections_optout_does_not_release_this_ones_root() {
        // Stand in for a concurrent worker thread serving an opted-out module.
        serve_module(true);
        assert_eq!(
            confinement_root(&daemon_serving_with_optout("/srv/strict", false)),
            Some(PathBuf::from("/srv/strict")),
            "a concurrent module's `insecure links = yes` must not unconfine \
             a connection whose own module never opted out"
        );
    }

    /// Non-vacuity companion: without the directive the same fixture keeps the
    /// module root. Without this the test above would also pass if
    /// `confinement_root` had simply been made to always return `None`.
    #[test]
    fn a_module_without_the_optout_keeps_its_confinement_root() {
        serve_module(false);
        assert_eq!(
            confinement_root(&daemon_serving("/srv/mod")),
            Some(PathBuf::from("/srv/mod")),
            "a default module must stay confined to its own root"
        );
    }

    /// The non-daemon arm takes the same short-circuit, driven by the local
    /// `--insecure-links` instead of a module directive.
    #[test]
    fn local_optout_releases_the_confine_root() {
        install_local_session(LocalInsecureLinks::from_local_flag(true), None);
        let connection = ConnectionConfig {
            confine_root: Some(PathBuf::from("/restricted")),
            ..Default::default()
        };
        assert_eq!(confinement_root(&connection), None);
    }

    /// Non-vacuity companion for the non-daemon arm.
    #[test]
    fn a_local_session_without_the_optout_keeps_its_confine_root() {
        install_local_session(LocalInsecureLinks::from_local_flag(false), None);
        let connection = ConnectionConfig {
            confine_root: Some(PathBuf::from("/restricted")),
            ..Default::default()
        };
        assert_eq!(
            confinement_root(&connection),
            Some(PathBuf::from("/restricted"))
        );
    }

    /// The daemon arm ignores a peer-supplied `--confine-root`: obeying it
    /// could only widen the module. Pins that the opt-out gate did not turn the
    /// two arms into a fallback chain.
    #[test]
    fn a_daemon_never_falls_back_to_a_peer_supplied_confine_root() {
        serve_module(false);
        let connection = ConnectionConfig {
            is_daemon_connection: true,
            daemon_module_root: None,
            confine_root: Some(PathBuf::from("/attacker-chosen")),
            ..Default::default()
        };
        assert_eq!(confinement_root(&connection), None);
    }
}
