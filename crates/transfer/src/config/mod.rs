//! Server configuration derived from the compact flag string and trailing arguments.

mod builder;
mod error;
mod served_root;

pub use builder::ServerConfigBuilder;
pub use error::BuilderError;
pub use served_root::ServedRoot;

use std::ffi::OsString;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use bandwidth::BandwidthLimitComponents;
use compress::zlib::CompressionLevel;
use metadata::{ChmodModifiers, GroupMapping, ModifyWindow, UserMapping};
use protocol::FilenameConverter;
use protocol::ProtocolVersion;
use protocol::filters::FilterRuleWireFormat;

use super::flags::ParsedServerFlags;
use super::role::ServerRole;

/// Reference directory types for remote transfers.
pub use engine::{ReferenceDirectory, ReferenceDirectoryKind};

/// File write behavior configuration for the receiver.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct WriteConfig {
    /// Call fsync() after writing each file (`--fsync`).
    pub fsync: bool,
    /// Write directly to destination without temp-file + rename (`--inplace`).
    pub inplace: bool,
    /// Per-file inplace for partial-dir basis files (CF_INPLACE_PARTIAL_DIR).
    ///
    /// When true, files whose basis comes from `--partial-dir` are written
    /// in-place (directly to the partial file) instead of using temp+rename.
    /// Other files still use the safe temp+rename path.
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c:814-815`: `if (compat_flags & CF_INPLACE_PARTIAL_DIR) inplace_partial = 1;`
    /// - `receiver.c:1294-1296`: `one_inplace = inplace_partial && partial_dir && ...`
    /// - `sender.c:688`: `updating_basis_file = (inplace_partial && fnamecmp_type == FNAMECMP_PARTIAL_DIR) || ...`
    pub inplace_partial: bool,
    /// Write data to device files instead of creating with mknod (`--write-devices`).
    pub write_devices: bool,
    /// Delay file updates until the end of the transfer (`--delay-updates`).
    ///
    /// When enabled, files are first written to a temporary holding directory
    /// and then moved into place at the end of the transfer. This makes the
    /// update more atomic from the perspective of other processes reading the
    /// destination tree.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:839`: `--delay-updates` option; `options.c:3627-3628` forwards it
    /// - `receiver.c`: deferred rename sweep at end of transfer
    pub delay_updates: bool,
    /// Defers symlink creation until after regular files and `--delay-updates`
    /// renames are in place (upstream `--delay-symlinks`).
    pub delay_symlinks: bool,
    /// Policy controlling io_uring usage for file I/O.
    pub io_uring_policy: fast_io::IoUringPolicy,
    /// Optional override for the io_uring submission queue depth (`--io-uring-depth=N`).
    ///
    /// `None` keeps the upstream default
    /// ([`fast_io::IoUringConfig::sq_entries`], 64). `Some(n)` overrides the
    /// default with a power-of-two value previously validated via
    /// [`fast_io::validate_io_uring_depth`].
    pub io_uring_depth: Option<u32>,
    /// Policy controlling I/O-level zero-copy syscalls (`sendfile`, `splice`,
    /// `copy_file_range`, io_uring `SEND_ZC`).
    ///
    /// Orthogonal to filesystem-level reflink cloning. When set to
    /// [`fast_io::ZeroCopyPolicy::Disabled`], the receiver routes through
    /// portable `read`/`write` loops and the sender skips `sendfile(2)`.
    pub zero_copy_policy: fast_io::ZeroCopyPolicy,
    /// Open source files with `O_NOATIME` (`--open-noatime`).
    ///
    /// Linux/Android only; ignored on other targets where `O_NOATIME` is
    /// not defined. Mirrors upstream `do_open` / `do_open_nofollow`
    /// (rsync 3.4.2 propagates `O_NOATIME` through both paths).
    ///
    /// # Upstream Reference
    ///
    /// - `syscall.c:1968-1978` - `do_open()` ORs `O_NOATIME` into flags.
    /// - `syscall.c:3217-3236` - `do_open_nofollow()` (added in 3.4.2).
    pub open_noatime: bool,
}

impl Default for WriteConfig {
    fn default() -> Self {
        Self {
            fsync: false,
            inplace: false,
            inplace_partial: false,
            write_devices: false,
            delay_updates: false,
            delay_symlinks: false,
            io_uring_policy: fast_io::IoUringPolicy::Auto,
            io_uring_depth: None,
            zero_copy_policy: fast_io::ZeroCopyPolicy::Auto,
            open_noatime: false,
        }
    }
}

/// Deletion behavior configuration.
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct DeletionConfig {
    /// Maximum number of deletions allowed (`--max-delete=NUM`).
    pub max_delete: Option<u64>,
    /// Delete files even if there are I/O errors (`--ignore-errors`).
    pub ignore_errors: bool,
    /// Whether deletions are deferred until after the transfer completes.
    ///
    /// True when the delete mode is `--delete-delay` or `--delete-after`.
    /// Controls timing of NDX_DEL_STATS in the goodbye phase.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3410`: `#define EARLY_DELETE_DONE_MSG() (!(delete_during == 2 || delete_after))`
    pub late_delete: bool,
    /// Whether the user explicitly asked for `--delete-before`.
    ///
    /// Plain `--delete` leaves this false: upstream resolves a bare
    /// `delete_mode` to `delete_during` at protocol >= 30 (compat.c:699-704)
    /// only after `set_allow_inc_recurse()` has run, so it never counts as a
    /// before-delete there.
    ///
    /// upstream: options.c:778 `--delete-before` sets `delete_before`;
    /// compat.c:179-181 disallows inc-recursion for a receiver with it.
    pub delete_before: bool,
    /// Whether the delete *pass* (the extraneous-entry decision) is deferred
    /// until after the per-file transfer completes.
    ///
    /// True ONLY for `--delete-after` (`delete_after` in upstream), which runs
    /// `do_delete_pass()` at the very end (generator.c:3451-3452) once every
    /// file - including each destination `.rsync-filter` merge file - has landed,
    /// so per-directory merge protect rules apply at delete time.
    ///
    /// NOT set for `--delete-delay` (`delete_during == 2`): upstream makes the
    /// delete *decision* during the walk (delete_in_dir via remember_delete,
    /// generator.c:412-413, 2362-2365) - before that directory's `.rsync-filter` has been
    /// received - so its victim set matches `--delete-during` / `--delete-before`,
    /// but it defers the physical unlink to `do_delayed_deletions()` after the
    /// whole transfer (generator.c:3449-3450). The receiver therefore *collects* the
    /// delay victims at the early site and *executes* them at the late site (a
    /// mid-transfer abort leaves them in place), rather than deferring the
    /// decision the way `--delete-after` does. This is distinct from
    /// [`late_delete`] (delay || after), which additionally governs the goodbye
    /// NDX_DEL_STATS timing and gates the late delete site.
    ///
    /// Verified empirically vs upstream 3.4.4: over SSH (inc-recurse), delay
    /// DELETES a per-dir-merge-protected entry while after PROTECTS it.
    ///
    /// [`late_delete`]: Self::late_delete
    pub delete_after: bool,
    /// Also delete filter-excluded entries from the destination
    /// (`--delete-excluded`). When set, the receiver's delete pass treats an
    /// excluded (non-protected) entry as deletable rather than protected.
    ///
    /// upstream: `options.c` `delete_excluded` global; `exclude.c:rule_matches()`
    /// drops the protection an exclude would otherwise grant during deletion.
    pub delete_excluded: bool,
    /// Suppress server-side `MSG_DELETED` emission when the client asked for
    /// no per-item output: no deletion or name info level and no forwarded
    /// `--log-format` (see `InfoFlags::reports_deletions`).
    ///
    /// upstream: `log.c:1192-1201` + `clientserver.c:1262-1266`.
    pub suppress_msg_deleted: bool,
}

/// Connection and protocol context configuration.
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct ConnectionConfig {
    /// When true, indicates client-side operation (daemon client mode).
    pub client_mode: bool,
    /// Indicates the transfer is over a daemon (rsync://) connection.
    pub is_daemon_connection: bool,
    /// Effective I/O timeout in whole seconds; `None` means "no timeout".
    ///
    /// This is oc-rsync's `io_timeout` global for a server process started over
    /// stdio: the CLI parses the client's forwarded `--timeout=N` into it, and
    /// `run_server_stdio` hands it to the handshake so the generator/sender loop
    /// derives its keep-alive half-interval from it. The daemon does not use
    /// this field - it reconciles the module directive with the forwarded value
    /// itself and puts the result straight on the `HandshakeResult`.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2991` - `set_io_timeout(io_timeout)` at the end of
    ///   `parse_arguments()`, which the server runs over the received argv.
    /// - `io.c:1380` - `set_io_timeout()` derives `allowed_lull` from it.
    pub io_timeout: Option<u32>,
    /// The diagnostic route this server process was asked for (upstream
    /// `msgs2stderr` with `saw_stderr_opt`): `None` keeps the default, which
    /// [`crate::writer::MessageRoute::resolve`] picks from the protocol. A daemon
    /// not run over a remote shell sets [`crate::writer::MessageRoute::Frames`].
    ///
    /// upstream: options.c:108, options.c:2387-2388, clientserver.c:1217-1218.
    pub msgs2stderr: Option<crate::writer::MessageRoute>,
    /// Name of the daemon module this server process is serving, when any.
    ///
    /// Mirrors upstream's `module_id` global: it is set exactly once, when the
    /// daemon selects a module for the connection, and gates the ` (in MODULE)`
    /// suffix that `full_fname()` appends to every quoted path in an error or
    /// warning. `None` for clients and for non-daemon (SSH) server processes,
    /// matching upstream's `module_id < 0`.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:861` - `module_id = i` in `rsync_module()`.
    /// - `util1.c:1670` - `if (module_id >= 0)` in `full_fname()`.
    pub daemon_module: Option<String>,
    /// Absolute on-disk root of the daemon module this server process serves.
    ///
    /// Mirrors upstream's `module_dir`/`module_dirlen` pair: the daemon
    /// `chdir()`s here before serving, so every path it later reports is
    /// rendered relative to this root and the server's real filesystem layout
    /// never reaches the client. oc-rsync does not `chdir()`, so the root is
    /// carried explicitly and stripped by
    /// `crate::full_fname::full_fname`. `None` outside a daemon server
    /// process, alongside [`daemon_module`](Self::daemon_module).
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:956` - `module_chdir = normalize_path(module_dir, ..)`
    /// - `clientserver.c:1099` - `change_dir(module_chdir, CD_NORMAL)`
    /// - `util1.c:1665` - `p1 = curr_dir + module_dirlen`
    pub daemon_module_root: Option<PathBuf>,
    /// The module root this session serves, upstream's `module_dir`, recorded
    /// once at session setup. `None` outside a daemon server process.
    ///
    /// [`daemon_module_root`](Self::daemon_module_root) is how the transfer
    /// spells its paths; this is where the module is. They differ when the
    /// daemon entered the module before its privilege drop and serves the
    /// transfer as `.`: upstream's `chdir()` leaves `module_dir` the real
    /// path, and every diagnostic and every name built from the root reads
    /// it here rather than from the cwd spelling.
    ///
    /// # Upstream Reference
    ///
    /// - `util1.c:1364-1371` - `sanitize_path()` roots a leading `/` at
    ///   `module_dir`
    /// - `util1.c:1662-1669` - `full_fname()` strips `module_dirlen`
    /// - `main.c:1380-1393`, `options.c:2894-2902` - the filter check strips
    ///   `module_dirlen`
    pub served_root: Option<ServedRoot>,
    /// The served module's `insecure links` setting, carried per connection.
    ///
    /// This is the daemon arm of upstream's `symlink_optout_allowed()`:
    /// `module_id >= 0 && lp_insecure_links(module_id)`. A peer-supplied
    /// `--insecure-links` can never reach it - a client cannot switch off a
    /// daemon's confinement - so it is read from the module, never from the
    /// forwarded argv.
    ///
    /// It lives on the connection rather than in a process-global because oc
    /// serves each daemon connection on a worker thread of ONE process, while
    /// upstream forks a child per connection. A global answers whichever module
    /// published last, so a module with `insecure links = yes` would switch off
    /// the confinement of a *concurrent* connection to a module that never
    /// opted out - measured at 47 of 80 concurrent rounds before this field
    /// existed. `false` outside a daemon server process, which is the safe
    /// default and upstream's own (`options.c:144` `int insecure_links = 0;`).
    ///
    /// # Upstream Reference
    ///
    /// - `syscall.c:158-162` - `symlink_optout_allowed()`; the `am_daemon` arm
    ///   is `module_id >= 0 && lp_insecure_links(module_id)`.
    /// - `syscall.c:152-157` - why a forwarded `--insecure-links` is inert here.
    pub daemon_insecure_links: bool,
    /// Whether the client asked for a dry run on this side only (`-M-n`).
    ///
    /// This side obeys the dry run, and refuses the options at the first file
    /// that would have to be sent, with [`crate::OptionsRejected`].
    pub dry_run_is_one_sided: bool,
    /// `--confine-root=DIR`: the confinement root for a NON-daemon server.
    ///
    /// Upstream keeps one `confinement_root()` accessor and picks the root by
    /// role - `am_daemon ? module_dir : confine_root` - so the two never apply
    /// at once. A daemon deliberately ignores `--confine-root`: its module
    /// directory is already the boundary, and the option arrives in a
    /// peer-supplied argv, where honouring it could only *widen* the module
    /// (options.c:2862-2866). Mirrored by
    /// [`GeneratorContext::source_open`](crate::generator::GeneratorContext),
    /// which reads [`daemon_module_root`](Self::daemon_module_root) for a
    /// daemon and this field otherwise.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:68-69` - `confine_root` / `confine_rootlen`
    /// - `options.c:2862-2879` - daemon-ignores / absolute / normalize rules
    /// - `syscall.c:183` - `confinement_root()`
    pub confine_root: Option<PathBuf>,
    /// Filter rules to send to remote daemon (client_mode only).
    pub filter_rules: Vec<FilterRuleWireFormat>,
    /// The session's CVS ignore list, which every `C` rule this side expands
    /// stands for. A client hands in the list its own arguments were expanded
    /// against; a server starts a fresh one per session, as each forked
    /// upstream daemon child does (exclude.c:1489-1496).
    pub cvs_session: filters::CvsSession,
    /// Optional filename encoding converter for `--iconv` support.
    pub iconv: Option<FilenameConverter>,
    /// Whether both sides number files in the order they were sent, when that
    /// is not simply "a converter is configured".
    ///
    /// A server sets it from the client's first argument pass: under `-s` the
    /// second pass can still add or clear `--iconv`, which changes the
    /// conversion but no longer the numbering. `None` follows
    /// [`iconv`](Self::iconv).
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2516-2521` - `need_unsorted_flist` is set only while
    ///   `protect_args != 2`, that is, in the first pass
    pub unsorted_flist: Option<bool>,
    /// Whether the session runs under `--protect-args` / `--secluded-args`
    /// (upstream `protect_args`). A server learns it from the client's `-s`;
    /// a client takes it from its own resolved option.
    pub protect_args: bool,
    /// Optional compression level for zlib compression (0-9).
    pub compression_level: Option<CompressionLevel>,
    /// Explicit compression algorithm from `--compress-choice`.
    ///
    /// When set, bypasses vstring compression negotiation and uses this
    /// algorithm directly. Both sides must agree (the client sends
    /// `--compress-choice=ALGO` to the server, which sets the same field).
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c:553`: compression vstrings skipped when compress_choice is set
    /// - `options.c:3553`: `--compress-choice=ALGO` sent as long-form arg
    pub compress_choice: Option<protocol::CompressionAlgorithm>,
    /// Worker thread count for zstd's `ZSTD_c_nbWorkers` (`--compress-threads=N`).
    ///
    /// `None` keeps zstd single-threaded, matching upstream's
    /// `do_compression_threads = 0` default. Only meaningful when zstd is the
    /// negotiated compression algorithm.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:98`: `do_compression_threads` global
    /// - `token.c:752`: `ZSTD_CCtx_setParameter(.., ZSTD_c_nbWorkers, ..)`
    pub compression_threads: Option<std::num::NonZeroU8>,
    /// Whole-stream compression store triggered by a daemon module's
    /// `dont compress = *` (upstream's match-all special case).
    ///
    /// When true and the negotiated codec is zlib/zlibx, the sender initialises
    /// the deflate stream at level 0 (store) for the entire transfer rather than
    /// compressing per block. Mirrors upstream `init_set_compression()`, where a
    /// bare `*` in the sender's dont-compress match list sets
    /// `per_file_default_level = skip_compression_level`. Has no effect on
    /// zstd/lz4, which use `do_compression_level`. A client's `--skip-compress`
    /// never sets this: upstream discards it (`f = ""`).
    ///
    /// # Upstream Reference
    ///
    /// - `token.c:213-217`: `init_set_compression()` `*` match-string optimization
    /// - `token.c:381`: `deflateInit2(.., per_file_default_level, ..)` (zlib store)
    /// - `token.c:751`: zstd uses `do_compression_level`, ignoring the match-all case
    /// - `token.c:189-190`: non-daemon `--skip-compress` sets `f = ""`
    pub dont_compress_match_all: bool,
    /// Pre-read `--files-from` data for forwarding to a remote daemon.
    ///
    /// When the client has `--files-from` pointing to stdin or a local file,
    /// the data is read upfront and stored here. During a pull transfer the
    /// client forwards this data to the daemon's generator over the protocol
    /// stream so it can build its file list from the forwarded filenames.
    ///
    /// The data is in the wire format produced by
    /// [`protocol::forward_files_from`]: NUL-separated filenames terminated
    /// by a double-NUL sentinel.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:forward_filesfrom_data()` - forwards local file to socket
    /// - `main.c:1551` - `start_filesfrom_forwarding(filesfrom_fd)`
    pub files_from_data: Option<Vec<u8>>,
    /// Why the list for [`Self::files_from_data`] could not be read. The run ends
    /// with it where the list is due, so a failed connection is reported first.
    pub files_from_failure: Option<String>,
    /// The client's `--copy-as=USER[:GROUP]` spec. It is never forwarded:
    /// the client takes the identity itself, the receiver before its filter
    /// list and the sender after it.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1511`, `main.c:1546` - `become_copy_as_user()` in `client_run()`
    pub copy_as: Option<std::ffi::OsString>,
    /// Remote source arguments the client requested on a pull, recorded as
    /// implied includes to validate the received file list (CVE-2022-29154).
    ///
    /// Populated only by a client-receiver pulling from a remote sender. The
    /// receiver rejects any incoming file-list name not covered by these args,
    /// preventing a malicious sender from injecting unrequested files. Empty
    /// (the default) leaves the check inactive, matching upstream's behaviour
    /// when `trust_sender_args` is set (local, server, `--trust-sender`,
    /// old-style, or `files-from-host` transfers).
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1775,1799` - `add_implied_include()` per requested source arg
    /// - `exclude.c:476` `add_implied_include()`
    /// - `flist.c:1391` `recv_file_entry()` - the receiver-side name check
    pub implied_source_args: Vec<Vec<u8>>,
    /// Whether the leading daemon module name must be stripped from each
    /// [`implied_source_args`] entry before it is compiled into an implied
    /// include rule.
    ///
    /// This mirrors the `skip_daemon_module` argument upstream passes to
    /// `add_implied_include()`: it is set only when the recorded arg is a raw
    /// daemon `module/path` operand (`main.c:1799` passes `daemon_connection`).
    /// Forwarded `--files-from` entries are already module-relative and must
    /// never be stripped (`io.c:531,568` pass `0`), so this stays `false` for
    /// them even on a daemon connection.
    ///
    /// It is recorded as a stable flag rather than being re-derived at
    /// validation time because [`files_from_data`] is consumed (taken) while
    /// forwarding the list to the sender, so it is already empty by the time
    /// the receiver validates the incoming file list.
    ///
    /// # Upstream Reference
    ///
    /// - `exclude.c:494-499` `add_implied_include()` - the module-name strip
    /// - `main.c:1799` - daemon operand recorded with `skip_daemon_module=1`
    /// - `io.c:531,568` - files-from entries recorded with `skip_daemon_module=0`
    ///
    /// [`implied_source_args`]: Self::implied_source_args
    /// [`files_from_data`]: Self::files_from_data
    pub implied_skip_daemon_module: bool,
    /// Effective `--bwlimit` rate applied to the sender's outbound socket
    /// writes.
    ///
    /// `Some` only when the local process is the sender (`am_sender`) and a
    /// non-zero limit is in effect: a client push, an SSH `--server --sender`,
    /// or a daemon-sender on a pull. The receiver leaves this `None`, mirroring
    /// upstream `main.c:1176` where the receiver sets `bwlimit_writemax = 0`.
    /// A `None` value (or a zero rate) is a no-op passthrough on the wire.
    ///
    /// The live [`bandwidth::BandwidthLimiter`] is constructed from these
    /// components at transfer start and installed on the sender's socket writer.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:1022-1023,1050` - clamp each write to `bwlimit_writemax`, then
    ///   `sleep_for_bwlimit(n)`.
    /// - `options.c:3026-3028` - `bwlimit_writemax = bwlimit * 128`, min 512.
    /// - `main.c:1176` - the receiver disables its own bwlimit.
    pub bwlimit: Option<BandwidthLimitComponents>,
}

impl ConnectionConfig {
    /// The module root this process serves **as the daemon**, or `None` when it
    /// is not one.
    ///
    /// This is oc-rsync's `am_daemon`, and it is deliberately not
    /// [`is_daemon_connection`](Self::is_daemon_connection). That flag is set on
    /// BOTH ends of an `rsync://` transfer - the connecting client sets it too -
    /// while upstream's `am_daemon` is true only in the serving process. Every
    /// confinement decision upstream gates on `am_daemon` must read this
    /// instead, or a client pulling from a daemon has a daemon's confinement
    /// applied to its own local destination, which upstream leaves unconfined.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:1133` - `use_secure_symlinks = am_daemon &&
    ///   (!am_chrooted || module_dirlen)`
    /// - `syscall.c:183` - `confinement_root()` yields `module_dir` only when
    ///   `am_daemon`
    /// - `receiver.c:186` - `if (!am_daemon || ...)` takes the plain-open arm
    #[must_use]
    pub fn served_module_root(&self) -> Option<&Path> {
        if self.is_daemon_connection {
            self.daemon_module_root.as_deref()
        } else {
            None
        }
    }

    /// Reports whether file numbers address the list in send order: upstream's
    /// `need_unsorted_flist`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3146-3149` - "both sides will use the unsorted index number"
    #[must_use]
    pub fn needs_unsorted_flist(&self) -> bool {
        self.unsorted_flist.unwrap_or(self.iconv.is_some())
    }

    /// The converter that transcodes a `--files-from` list carried over the
    /// connection, or `None` when the list travels verbatim.
    ///
    /// This is upstream's `filesfrom_convert`: it is set only under
    /// `protect_args` with an open iconv handle. The side test upstream adds
    /// (`filesfrom_host` on the sender, `!filesfrom_host` on the receiver)
    /// always holds where this is consulted - a sender reading the list off
    /// the wire, or a receiver forwarding a list it opened locally.
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c:836-843` - `if (protect_args && files_from)` gates
    ///   `filesfrom_convert`
    /// - `io.c:521` - `forward_filesfrom_data()` converts only under it
    /// - `flist.c:2843` - `send_file_list()` adds `RL_CONVERT` only under it
    #[must_use]
    pub fn files_from_converter(&self) -> Option<&FilenameConverter> {
        self.iconv.as_ref().filter(|_| self.protect_args)
    }
}

/// File selection and filtering options for transfer candidates.
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct FileSelectionConfig {
    /// Minimum file size in bytes. Files smaller than this are skipped.
    pub min_file_size: Option<u64>,
    /// Maximum file size in bytes. Files larger than this are skipped.
    pub max_file_size: Option<u64>,
    /// Skip updating files that already exist at the destination (`--ignore-existing`).
    pub ignore_existing: bool,
    /// Skip creating new files - only update existing files (`--existing`).
    pub existing_only: bool,
    /// Compare only file sizes, ignoring modification times (`--size-only`).
    pub size_only: bool,
    /// Modification-time comparison tolerance (`--modify-window`).
    ///
    /// When zero (the default) the quick-check requires exact whole-second
    /// mtime equality. When positive, two mtimes are treated as equal if their
    /// whole-second delta does not exceed this value. When negative, a
    /// nanosecond-exact comparison is required, matching upstream
    /// `util1.c:same_time()` (the signed `int modify_window`) consulted via
    /// `generator.c:quick_check_ok()`.
    pub modify_window: ModifyWindow,
    /// Path for `--files-from` when the server reads the file list directly.
    ///
    /// `-` is the protocol stream, unless [`Self::files_from_stdin`] is set.
    pub files_from_path: Option<String>,
    /// The list is this process's own standard input: a pushing client was given
    /// `--files-from=-`. It is read like a local file, not from the peer.
    ///
    /// upstream: `options.c:3143-3144` - `filesfrom_fd = 0`.
    pub files_from_stdin: bool,
    /// The list, when the client has opened it already. It is read instead of
    /// [`Self::files_from_path`].
    pub files_from_file: Option<protocol::FilesFromFile>,
    /// The names of the list, when this process has read it already. They are
    /// used instead of [`Self::files_from_path`].
    pub files_from_names: Option<Vec<Vec<u8>>>,
    /// Use NUL bytes as delimiters for `--files-from` input (`--from0`).
    pub from0: bool,
    /// Silently skip source entries that do not exist (`--ignore-missing-args`).
    ///
    /// When true and a top-level source path (or `--files-from` entry) returns
    /// ENOENT during file list building, the entry is silently omitted from the
    /// file list with no error or warning.
    ///
    /// Mutually exclusive with `delete_missing_args` - if both are set,
    /// `delete_missing_args` takes precedence (upstream: `missing_args == 2`).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:send_file_list()` - `missing_args == 1`
    /// - `options.c:784` - `--ignore-missing-args`
    pub ignore_missing_args: bool,
    /// Delete destination entries whose source has vanished (`--delete-missing-args`).
    ///
    /// When true and a top-level source path (or `--files-from` entry) returns
    /// ENOENT during file list building, a mode-0 sentinel entry is emitted into
    /// the file list. The receiver interprets this sentinel as an instruction to
    /// delete the corresponding destination path.
    ///
    /// Takes precedence over `ignore_missing_args` when both are set.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:send_file_list()` - `missing_args == 2`
    /// - `options.c:783` - `--delete-missing-args`
    pub delete_missing_args: bool,
}

/// Configuration supplied to the server entry point.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ServerConfig {
    /// Server-side role negotiated via `--server` / `--sender`.
    pub role: ServerRole,
    /// Requested protocol version; capped during handshake.
    pub protocol: ProtocolVersion,
    /// `--protocol=N` from the server argv, stored verbatim.
    ///
    /// upstream: options.c:912 binds `--protocol` straight into
    /// `protocol_version` as a `POPT_ARG_INT`, so the server advertises any
    /// value it is handed and only `setup_protocol()` range-checks the
    /// negotiated result (compat.c:637-646). `None` advertises the newest
    /// supported version.
    pub protocol_arg: Option<i32>,
    /// Raw compact flag string provided by the client.
    pub flag_string: String,
    /// Parsed transfer options from the flag string.
    pub flags: ParsedServerFlags,
    /// Remaining positional arguments passed to the server.
    pub args: Vec<OsString>,
    /// Connection and protocol context configuration.
    pub connection: ConnectionConfig,
    /// Reference directories for basis file lookup (`--compare-dest`, `--copy-dest`, `--link-dest`).
    pub reference_directories: Vec<ReferenceDirectory>,
    /// Deletion behavior configuration.
    pub deletion: DeletionConfig,
    /// File write behavior configuration.
    pub write: WriteConfig,
    /// Optional user-specified checksum seed from `--checksum-seed=NUM`.
    ///
    /// When `Some(seed)`, the server uses this fixed seed instead of generating
    /// a random one. This makes transfers reproducible (useful for testing/debugging).
    ///
    /// When `None`, the server generates a seed from current time XOR PID
    /// (matching upstream rsync's default behavior).
    ///
    /// A value of `0` means "use current time" in upstream rsync, which is
    /// equivalent to `None` (the default random seed generation).
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:170`: `int checksum_seed = 0;` (signed storage)
    /// - `options.c:913`: `POPT_ARG_INT` parse, so the full `i32` range is legal
    /// - `compat.c:849`: `checksum_seed = time(NULL) ^ (getpid() << 6);` (default)
    pub checksum_seed: Option<i32>,
    /// Optional checksum algorithm override from `--checksum-choice`.
    ///
    /// When set, forces the negotiated checksum algorithm for the transfer
    /// protocol instead of using automatic negotiation. Propagated from
    /// the client configuration to ensure both sides agree on the algorithm.
    pub checksum_choice: Option<protocol::ChecksumAlgorithm>,
    /// Whole-file checksum named by `--checksum-choice` (its second
    /// component, or its only one), or `None` to negotiate.
    ///
    /// upstream: checksum.c:214-223 keeps `file_sum_nni` apart from the
    /// transfer sum. A sender computing `--checksum` sums refuses `none`
    /// (checksum.c:636-639).
    pub file_checksum_choice: Option<protocol::ChecksumAlgorithm>,
    /// Fixed delta block length from `-B` / `--block-size`, when the operator
    /// set one.
    ///
    /// The receiving side owns this value: it is the generator that sizes the
    /// blocks it checksums, so the sender never consults it. `None` selects the
    /// square-root heuristic.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2085` - `OPT_BLOCK_SIZE` stores the parsed size in the
    ///   `block_size` global.
    /// - `options.c:3517-3519` - the client re-emits it to the server as a
    ///   standalone `-B%u` token, so a server receiver parses it back into the
    ///   same global.
    /// - `generator.c:811-812` - `if (block_size) blength = block_size;` is the
    ///   single point where it displaces the heuristic.
    pub block_size: Option<NonZeroU32>,
    /// Disables sender path safety checks when true (`--trust-sender`).
    ///
    /// When false (default), the receiver validates file list entries from the
    /// sender to prevent directory traversal attacks:
    /// - Rejects entries with absolute paths (when not using `--relative`)
    /// - Rejects entries containing `..` path components
    ///
    /// When true, these checks are skipped. This flag is purely receiver-side
    /// and does not affect the wire protocol.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1098`: `clean_fname(thisname, CFN_REFUSE_DOT_DOT_DIRS)`
    /// - `options.c:875`: `--trust-sender` option definition
    /// - `options.c:3219`: trust_sender logic for args and filter
    pub trust_sender: bool,
    /// Optional wall-clock deadline for the transfer (`--stop-at` / `--stop-after`).
    ///
    /// When set, the transfer stops gracefully at the next file boundary after
    /// the deadline has passed. The current file finishes before stopping.
    /// This mirrors upstream rsync's `--stop-at` / `--stop-after` / `--time-limit`
    /// behavior.
    ///
    /// Deviation from upstream: upstream checks the deadline on every
    /// `perform_io()` pass, so it can stop mid-file.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:175` - `stop_at_utime` global
    /// - `io.c:1013-1015 perform_io()` - the deadline check
    pub stop_at: Option<SystemTime>,
    /// Use unstable sort (qsort) instead of stable merge sort for file lists.
    ///
    /// When true, uses `sort_unstable_by` which corresponds to upstream rsync's
    /// `--qsort` flag that selects the C library `qsort()` instead of the default
    /// merge sort. The unstable sort may be faster but does not preserve relative
    /// order of equal elements.
    ///
    /// Default is false (stable merge sort).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2255`: `if (use_qsort) qsort(...); else fsort_tmp(...);`
    /// - `options.c:901`: `--qsort` flag definition
    pub qsort: bool,
    /// Whether `--no-inc-recursive` turned incremental recursion off.
    ///
    /// Default is false: upstream's `allow_inc_recurse` starts at 1.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:664-667`: `--inc-recursive` / `--no-inc-recursive` set it.
    /// - `compat.c:175-176`: `set_allow_inc_recurse()` only ever clears it.
    pub no_inc_recurse: bool,
    /// Whether `--partial-dir` is configured.
    ///
    /// Together with `--delay-updates`, which implies a partial dir, this is the
    /// `partial_dir` term of the receiver's per-file in-place decision.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3052-3053`: `if (delay_updates && !partial_dir) partial_dir = tmp_partialdir;`
    /// - `receiver.c:1294-1296`: `one_inplace = inplace_partial && partial_dir && ...`
    pub has_partial_dir: bool,
    /// Directory path for storing partial files on interrupt (`--partial-dir=DIR`).
    ///
    /// When set, interrupted transfers move the incomplete temp file into this
    /// directory instead of deleting it. On subsequent transfers, the receiver
    /// checks this directory for a basis file to resume from.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:partial_dir` - `--partial-dir=DIR` option
    /// - `cleanup.c:_exit_cleanup()` - `handle_partial_dir()` moves the temp file into the
    ///   partial dir on interrupt
    pub partial_dir: Option<std::path::PathBuf>,
    /// Backup directory path (long-form `--backup-dir=DIR`).
    ///
    /// When set with `--backup`, displaced files are placed in this directory
    /// hierarchy instead of alongside the destination files.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3537`: `--backup-dir=DIR` server option
    pub backup_dir: Option<std::path::PathBuf>,
    /// Backup file suffix (long-form `--backup-suffix=SUFFIX`).
    ///
    /// Overrides the default `~` suffix for backup files. When `--backup-dir`
    /// is set, the default suffix is empty.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3543`: forwarded to the server as `--suffix=SUFFIX`
    pub backup_suffix: Option<String>,
    /// Daemon-side filter rules from module configuration.
    ///
    /// These rules are enforced by the daemon regardless of what the client sends.
    /// Built from the module's `filter`, `exclude`, `include`, `exclude_from`,
    /// and `include_from` parameters in `rsyncd.conf`.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:rsync_module()` - builds `daemon_filter_list` from
    ///   `lp_filter()`, `lp_include()`, `lp_exclude()`, `lp_include_from()`,
    ///   `lp_exclude_from()` before the transfer starts.
    pub daemon_filter_rules: Vec<FilterRuleWireFormat>,
    /// Filter rules the client passed in the daemon's server argv.
    ///
    /// A client reaches these with `-M` / `--remote-option`: `--filter`,
    /// `--exclude`, `--include`, `--exclude-from`, `--include-from` and `-F`.
    /// The daemon builds them already confined to the module and gated by
    /// [`Self::daemon_filter_rules`]; they rank after those and before the
    /// rules the client later sends on the filter list.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:1879-1915` - `parse_arguments()` adds them to `filter_list`
    ///   before `recv_filter_list()` (`exclude.c:1991`) appends the stream.
    pub argv_filter_rules: Vec<FilterRuleWireFormat>,
    /// File selection and filtering configuration.
    pub file_selection: FileSelectionConfig,
    /// Whether `--stats` was requested, enabling detailed transfer statistics.
    ///
    /// Maps to upstream's `INFO_GTE(STATS, 2)` condition. When true, deletion
    /// statistics (NDX_DEL_STATS) are sent during the goodbye phase.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2510-2512`: `do_stats` raises `info_levels[INFO_STATS]` to 2+
    /// - `generator.c:3413,3464`: `INFO_GTE(STATS, 2)` gates `write_del_stats()`
    pub do_stats: bool,
    /// Temporary directory for receiving files before final placement.
    ///
    /// When set, temporary files are created in this directory instead of alongside
    /// the destination file. After successful transfer, the temp file is renamed
    /// to its final location. This is useful when the destination is on a slow or
    /// network-mounted filesystem.
    ///
    /// Sources: client `--temp-dir` argument, daemon `temp dir` module parameter.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3675`: `--temp-dir` server option
    /// - `receiver.c:349`: `get_tmpname()` uses `tmpdir` when set
    /// - `loadparm.c`: `temp dir` daemon module parameter
    pub temp_dir: Option<std::path::PathBuf>,
    /// When true, store privileged metadata (uid/gid, devices, special files) in
    /// the `user.rsync.%stat` xattr instead of applying it directly to inodes.
    ///
    /// Set either by the client's own `--fake-super` flag (for whichever role
    /// the local process plays over SSH/daemon transport - see
    /// `core::client::remote::flags::apply_common_server_flags`) or by the
    /// daemon module's `fake super = yes` directive in `rsyncd.conf(5)`, which
    /// lets a non-root daemon receive ownership and special-file metadata from
    /// a privileged client by recording it in xattrs that a later privileged
    /// restore can replay.
    ///
    /// Mirrors upstream's behaviour where `--fake-super` "only affects the
    /// side where the option is used" (`rsync.1`) and is never sent over the
    /// wire, and where a daemon module with `fake super = yes` independently
    /// demotes the receiver's `am_root` to the fake-super marker (`-1`) even
    /// when the client did not request it.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c` `set_fake_super()` - `--fake-super` sets `am_root = -1`
    ///   on the process where the option was given
    /// - `clientserver.c:1238-1241` - daemon `fake super = yes` demotes
    ///   `am_root` and forces `--fake-super` semantics on the receiver
    /// - `loadparm.c` - `fake super` module parameter
    /// - `rsync.c:set_file_attrs()` - fake-super stores ownership in xattrs
    pub fake_super: bool,
    /// `--super` (`Some(true)`) or `--no-super` (`Some(false)`) as last given;
    /// `None` keeps the euid default.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:703-705` - `--super` sets `am_root = 2`, `--no-super`
    ///   sets `am_root = 0`, and the last of them and `--fake-super` wins
    /// - `main.c:2090` - `am_root` starts as `our_uid == ROOT_UID`
    pub super_mode: Option<bool>,
    /// Daemon module `incoming chmod` modifiers applied to received files.
    ///
    /// Parsed from the module's `incoming chmod = SPEC` directive in
    /// `rsyncd.conf`. When set, the receiver rewrites the destination mode
    /// according to the chmod-spec clauses before finalising on-disk
    /// permissions. Push transfers (client to daemon) consult this value;
    /// pull transfers ignore it.
    ///
    /// Daemon-config-driven; never populated from a client `--chmod` flag.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:rsync_module()` - `parse_chmod(lp_xxx_chmod(i), &daemon_chmod_modes)`
    /// - `loadparm.c` - `incoming chmod` module parameter
    /// - `generator.c` / `receiver.c` - `daemon_chmod_modes` applied to incoming entries
    pub daemon_incoming_chmod: Option<ChmodModifiers>,
    /// Daemon module `outgoing chmod` modifiers applied to sent files.
    ///
    /// Parsed from the module's `outgoing chmod = SPEC` directive in
    /// `rsyncd.conf`. When set, the sender rewrites the mode emitted on the
    /// wire for each file list entry according to the chmod-spec clauses.
    /// Pull transfers (daemon to client) consult this value; push transfers
    /// ignore it.
    ///
    /// Daemon-config-driven; never populated from a client `--chmod` flag.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:rsync_module()` - `parse_chmod(lp_xxx_chmod(i), &daemon_chmod_modes)`
    /// - `loadparm.c` - `outgoing chmod` module parameter
    /// - `flist.c:make_file()` - `daemon_chmod_modes` applied during flist build
    pub daemon_outgoing_chmod: Option<ChmodModifiers>,
    /// Client `--chmod` modifiers applied by the receiver on a pull.
    ///
    /// Parsed from the client's `--chmod=SPEC` flag. `--chmod` is never
    /// forwarded to the remote (it is absent from `options.c` server_options),
    /// so on a pull the local client IS the receiver and applies the modifiers
    /// itself when finalising on-disk permissions. Distinct from
    /// `daemon_incoming_chmod`, which is module-config-driven; on a pull that
    /// field is always `None` while this one carries the client flag.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2185` - `parse_chmod(arg, &chmod_modes)` parses `--chmod`
    /// - `flist.c:1245` - `recv_file_entry()` calls `tweak_mode(mode,
    ///   chmod_modes)` on the receiver as it reads each incoming entry
    /// - `chmod.c:292 tweak_mode()` - applies the AND/OR mode clauses
    pub chmod: Option<ChmodModifiers>,
    /// Parsed `--usermap=SPEC` rules forwarded by the client.
    ///
    /// Receiver-side: applied at metadata-apply time to remap each entry's UID
    /// before it is written to disk. The client encodes the spec as a single
    /// `--usermap=VAL` arg in `server_options()` and the daemon's option
    /// parser (`apply_long_form_args`) restores it here.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3657` - `args[ac++] = safe_arg("--usermap", usermap)`
    /// - `uidlist.c:parse_name_map()` - parses the spec into the recv-side map
    /// - `uidlist.c:recv_id_list()` - applies the map per file-list entry
    pub user_mapping: Option<UserMapping>,
    /// Parsed `--groupmap=SPEC` rules forwarded by the client.
    ///
    /// Receiver-side: applied at metadata-apply time to remap each entry's GID
    /// before it is written to disk. The client encodes the spec as a single
    /// `--groupmap=VAL` arg in `server_options()` and the daemon's option
    /// parser (`apply_long_form_args`) restores it here.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3660` - `args[ac++] = safe_arg("--groupmap", groupmap)`
    /// - `uidlist.c:parse_name_map()` - parses the spec into the recv-side map
    /// - `uidlist.c:recv_id_list()` - applies the map per file-list entry
    pub group_mapping: Option<GroupMapping>,
    /// When true, munge symlink targets with the `/rsyncd-munged/` prefix.
    ///
    /// Sourced from the daemon module's `munge symlinks` directive (or its
    /// `!use_chroot` auto default). Mirrors upstream's `munge_symlinks`
    /// global. Propagated into `ParsedServerFlags::munge_symlinks` when the
    /// server config is consumed so the sender (strip on `readlink()`) and
    /// receiver (prepend on `symlink()` write) apply the bidirectional
    /// transform.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:1110-1111` - daemon sets `munge_symlinks` from
    ///   `lp_munge_symlinks()`.
    /// - `flist.c:521-524` - sender strips the prefix.
    /// - `flist.c:1544-1547` - receiver prepends the prefix.
    pub munge_symlinks: bool,
    /// When true, a received symlink target is sanitized so it cannot climb
    /// above the module root (applied only when munging is off).
    ///
    /// Mirrors upstream's `sanitize_paths` global, which only a daemon server
    /// sets, and only for a module whose path survives the chroot: a module
    /// outside a chroot, or one split by a `/./` marker. A module chrooted to
    /// its own root leaves it off, so its targets are stored verbatim.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:1107-1108` - `if (module_dirlen) sanitize_paths = 1`.
    /// - `flist.c:1103-1104` - a received name is sanitized, so an empty one is `.`.
    /// - `flist.c:1576-1577` - `if (sanitize_paths && !munge_symlinks && *bp)
    ///   sanitize_path(bp, bp, "", lastdir_depth, SP_DEFAULT)`.
    pub sanitize_paths: bool,
}

/// Parses a forwarded `-B<digits>` / `--block-size=NUM` value into the
/// [`ServerConfig::block_size`] field.
///
/// Shared by every side that decodes a peer's argument vector - the `--server`
/// argv parser and the daemon's long-form parser - so the bound check exists
/// once rather than once per decoder.
///
/// upstream: options.c:2076-2085 `OPT_BLOCK_SIZE` runs the same check on the
/// server as on the client: `parse_size_arg(arg, 'b', "block-size", 0,
/// max_blength, False)` with `max_blength = protocol_version < 30 ?
/// OLD_MAX_BLOCK_SIZE : MAX_BLOCK_SIZE`. A `0` means "unset" and falls back to
/// the square-root heuristic (`generator.c:811` tests `if (block_size)`), so it
/// maps to `None` rather than to an error.
///
/// # Errors
///
/// Returns a human-readable message when the value is not a plain integer or
/// exceeds the protocol's maximum block length.
pub fn parse_block_size_arg(
    value: &str,
    protocol: ProtocolVersion,
) -> Result<Option<NonZeroU32>, String> {
    let max_blength = if protocol < ProtocolVersion::V30 {
        engine::delta::MAX_BLOCK_SIZE_OLD
    } else {
        engine::delta::MAX_BLOCK_SIZE_V30
    };
    let parsed: u32 = value
        .trim()
        .parse()
        .map_err(|_| format!("invalid -B value '{value}': must be 0..{max_blength}"))?;
    if parsed > max_blength {
        return Err(format!(
            "invalid -B value '{value}': must be 0..{max_blength}"
        ));
    }
    Ok(NonZeroU32::new(parsed))
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::NEWEST,
            protocol_arg: None,
            flag_string: String::new(),
            flags: ParsedServerFlags::default(),
            args: Vec::new(),
            connection: ConnectionConfig::default(),
            reference_directories: Vec::new(),
            deletion: DeletionConfig::default(),
            write: WriteConfig::default(),
            checksum_seed: None,
            checksum_choice: None,
            file_checksum_choice: None,
            block_size: None,
            trust_sender: false,
            stop_at: None,
            qsort: false,
            no_inc_recurse: false,
            has_partial_dir: false,
            partial_dir: None,
            backup_dir: None,
            backup_suffix: None,
            daemon_filter_rules: Vec::new(),
            argv_filter_rules: Vec::new(),
            file_selection: FileSelectionConfig::default(),
            do_stats: false,
            temp_dir: None,
            fake_super: false,
            super_mode: None,
            daemon_incoming_chmod: None,
            daemon_outgoing_chmod: None,
            chmod: None,
            user_mapping: None,
            group_mapping: None,
            munge_symlinks: false,
            sanitize_paths: false,
        }
    }
}

impl ServerConfig {
    /// The partial dir in effect on this receiver: `--partial-dir`, or the
    /// `.~tmp~` that `--delay-updates` implies when none was given.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3052-3053` - `--delay-updates` without `--partial-dir`
    ///   sets `partial_dir = tmp_partialdir`
    #[must_use]
    pub fn partial_dir_in_effect(&self) -> Option<PathBuf> {
        match (&self.partial_dir, self.write.delay_updates) {
            (Some(dir), _) => Some(dir.clone()),
            (None, true) => Some(PathBuf::from(crate::disk_commit::DELAY_UPDATES_PARTIAL_DIR)),
            (None, false) => None,
        }
    }

    /// The rules a server consults: the module's own, then the client's argv
    /// rules, then the filter list it received.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:973-992` builds `daemon_filter_list` first;
    ///   `options.c:1879-1915` and then `exclude.c:1991` fill `filter_list`
    ///   in argv order, then stream order.
    #[must_use]
    pub fn server_filter_rules(
        &self,
        received: Vec<FilterRuleWireFormat>,
    ) -> Vec<FilterRuleWireFormat> {
        let mut rules = self.daemon_filter_rules.clone();
        rules.extend_from_slice(&self.argv_filter_rules);
        rules.extend(received);
        rules
    }
}

impl ServerConfig {
    /// Reports whether directory modification times should be omitted, folding
    /// in upstream's implicit `--backup`-without-`--backup-dir` rule.
    ///
    /// A plain `--backup` (no `--backup-dir`) implies omit-dir-times so a
    /// directory's mtime is never applied at creation, and the final retouch
    /// pass never re-sets it. Receiver-side only; the implication is never
    /// advertised as the sender `-O` letter (that stays gated on the explicit
    /// flag).
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2964-2965`: `if (make_backups && !backup_dir)
    ///   omit_dir_times = -1;`
    /// - `rsync.c:745`: `omit_dir_times && S_ISDIR(...)` adds `ATTRS_SKIP_MTIME`.
    /// - `generator.c:3279`: `need_retouch_dir_times = preserve_mtimes &&
    ///   !omit_dir_times`.
    #[must_use]
    pub fn effective_omit_dir_times(&self) -> bool {
        self.flags.omit_dir_times || (self.flags.backup && self.backup_dir.is_none())
    }

    /// Reports whether this side's options permit incremental recursion,
    /// mirroring upstream `set_allow_inc_recurse()`.
    ///
    /// `--no-inc-recursive` must be absent, recursion on and `--qsort` off,
    /// and a receiver additionally
    /// refuses it under `--delete-before`, `--delete-after`, `--delay-updates`
    /// or `--prune-empty-dirs`, all of which need the complete file list up
    /// front. Upstream's server-only `client_info` `'i'` clause is not part of
    /// this predicate: it gates what a server advertises, not what its options
    /// allow.
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c:177-182` - the option and receiver clauses mirrored here.
    /// - `compat.c:805-810` - a peer-set `CF_INC_RECURSE` this predicate
    ///   rejects aborts with `RERR_SYNTAX`.
    #[must_use]
    pub fn allows_inc_recurse(&self) -> bool {
        if self.no_inc_recurse || !self.flags.recursive || self.qsort {
            return false;
        }
        self.role == ServerRole::Generator
            || !(self.deletion.delete_before
                || self.deletion.delete_after
                || self.write.delay_updates
                || self.write.delay_symlinks
                || self.flags.prune_empty_dirs)
    }

    /// Returns the effective backup suffix, matching upstream rsync defaults.
    ///
    /// When `backup_suffix` is explicitly set, returns that value. Otherwise,
    /// returns `""` if `backup_dir` is set, or `"~"` as the default.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2919`: `backup_suffix = backup_dir ? "" : BACKUP_SUFFIX`
    pub fn effective_backup_suffix(&self) -> &str {
        match self.backup_suffix.as_deref() {
            Some(s) => s,
            None => {
                if self.backup_dir.is_some() {
                    ""
                } else {
                    "~"
                }
            }
        }
    }

    /// Applies upstream's `--append` implies `--inplace` promotion.
    ///
    /// Upstream runs one `parse_arguments()` in every peer, so the flag is
    /// already set by the time any consumer looks at it. oc parses the client
    /// CLI, the `--server` argv and the daemon's client args in three separate
    /// places, so the server-side halves pick the implication up here - the one
    /// path every role's config reaches before the transfer starts.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3031-3041` - `if (append_mode) { ...; inplace = 1; }`.
    /// - `options.c:3044-3049` - `if (write_devices) { ...; inplace = 1; }`, the
    ///   adjacent block carrying the same implication for `--write-devices`.
    ///   Both are evaluated here through `implies_inplace` so the two options
    ///   cannot drift apart the way they did when only `--append` was handled.
    /// - `receiver.c:1356` - `if (inplace || one_inplace)` selects the live
    ///   destination as the write target instead of a temp file.
    /// - `receiver.c:700-703` - `inplace_sizing` truncates the destination to the
    ///   received length.
    /// - `receiver.c:1462` - `|| inplace` retains a failed-verification partial
    ///   instead of discarding it.
    /// - `receiver.c:1514-1520` - `keptstr` reads "retained" off the same flag.
    /// - `sender.c:688` - `updating_basis_file` gates `match.c:262`.
    /// - `compat.c:716` - protocol < 29 refuses a basis dir with `inplace`.
    pub(crate) fn apply_append_implies_inplace(&mut self) {
        self.write.inplace = engine::write_strategy::implies_inplace(
            self.write.inplace,
            self.flags.append,
            self.write.write_devices,
        );
    }
}

impl ServerConfig {
    /// Upstream's `am_root` for this process: `--fake-super` (-1), `--super`
    /// (2), `--no-super` (0), the last one given winning, else the euid.
    ///
    /// upstream: options.c:703-705 sets it from the options, main.c:2090
    /// from the euid when none was given. Callers test its sign as upstream
    /// does - delete.c:229 withholds the owner-write grant when it is
    /// non-zero, xattrs.c:879-887 and :1006 choose what a receiver stores.
    #[must_use]
    pub fn am_root(&self) -> protocol::AmRoot {
        protocol::AmRoot::resolve(self.super_mode, self.fake_super, metadata::am_root())
    }

    /// Drops `--super`, `--no-super` and `--fake-super` once the process has
    /// switched to its `--copy-as` user, so [`Self::am_root`] and every
    /// `--fake-super` test see only the new euid.
    ///
    /// upstream: main.c:337 - `become_copy_as_user()` overwrites `am_root`
    /// with `our_uid == ROOT_UID`, and `--fake-super` is `am_root == -1`.
    pub(crate) fn adopt_copy_as_identity(&mut self) {
        self.super_mode = None;
        self.fake_super = false;
    }
}

impl ServerConfig {
    /// Promotes plain `--append` to `--append-verify` semantics for legacy
    /// (protocol < 30) peers.
    ///
    /// Pre-3.0.0 rsync (protocol 29 and earlier) always folds the existing
    /// destination prefix into the whole-file transfer checksum in append mode,
    /// so a modern peer must do the same. Otherwise its tail-only checksum
    /// mismatches the legacy peer's whole-file checksum, the receiver fails
    /// verification and triggers a phase-2 redo, and the redo desyncs the
    /// stream (observed as a garbage sum_head read against rsync 2.6.9). Plain
    /// `--append` (`append_mode == 1`) therefore behaves like `--append-verify`
    /// (`append_mode == 2`) once the negotiated protocol is below 30.
    ///
    /// This runs after the protocol version is finalized. The server arguments
    /// are already on the wire by then, so it changes only the local checksum
    /// range, never the wire arguments (upstream sends `--append` once for both
    /// modes at this point, promoting the mode internally afterwards).
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c:672-682` - `if (protocol_version < 30) { if (append_mode == 1) append_mode = 2; }`
    /// - `receiver.c:188` (rsync 2.6.9) - `if (append_mode)` folds the prefix into the sum,
    ///   versus `receiver.c:556` (rsync 3.5.3) `if (append_mode == 2 && mapbuf)`.
    pub(crate) fn promote_append_mode_for_protocol(&mut self, protocol: ProtocolVersion) {
        if protocol.as_u8() < 30 && self.flags.append && !self.flags.append_verify {
            self.flags.append_verify = true;
        }
    }

    /// Builds a [`ServerConfig`] from the compact flag string and positional arguments.
    ///
    /// An empty flag string is valid: upstream's `server_options()` omits the
    /// compact string when no short option is set (options.c:3460), and the
    /// server's popt parse has no slot that requires one.
    pub fn from_flag_string_and_args(
        role: ServerRole,
        flag_string: String,
        args: Vec<OsString>,
    ) -> Result<Self, String> {
        let flags = if flag_string.trim().is_empty() {
            ParsedServerFlags::default()
        } else {
            ParsedServerFlags::parse(&flag_string)
                .map_err(|e| format!("invalid flag string: {e}"))?
        };

        Ok(Self {
            role,
            flag_string,
            flags,
            args,
            ..Self::default()
        })
    }
}

#[cfg(test)]
mod builder_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    /// options.c:703-705 and main.c:2090: `--fake-super` (-1) or `--super`
    /// (2) make am_root non-zero, `--no-super` makes it 0, and without
    /// either the euid decides.
    #[test]
    fn am_root_follows_upstream_tri_state() {
        use protocol::AmRoot;
        let mut config = ServerConfig::default();
        assert_eq!(config.am_root().is_privileged(), metadata::am_root());
        config.super_mode = Some(true);
        assert_eq!(config.am_root(), AmRoot::Privileged);
        config.super_mode = Some(false);
        assert_eq!(config.am_root(), AmRoot::Unprivileged);
        config.fake_super = true;
        assert_eq!(config.am_root(), AmRoot::FakeSuper);
    }

    /// options.c:3052-3053: `--delay-updates` without `--partial-dir` makes
    /// `.~tmp~` the partial dir, so a sender's partial-dir basis names a file
    /// there; an explicit `--partial-dir` wins, and without either there is
    /// none.
    #[test]
    fn partial_dir_in_effect_includes_the_delay_updates_default() {
        let mut config = ServerConfig::default();
        assert_eq!(config.partial_dir_in_effect(), None);
        config.write.delay_updates = true;
        assert_eq!(
            config.partial_dir_in_effect(),
            Some(PathBuf::from(".~tmp~"))
        );
        config.partial_dir = Some(PathBuf::from("pd"));
        assert_eq!(config.partial_dir_in_effect(), Some(PathBuf::from("pd")));
        config.write.delay_updates = false;
        assert_eq!(config.partial_dir_in_effect(), Some(PathBuf::from("pd")));
    }
    /// main.c:337: after `--copy-as` switched user, am_root is the new euid's
    /// verdict alone. A root `--fake-super --copy-as=nobody` pull must store
    /// no `user.rsync.%stat`, as 3.5.2 stores none.
    #[test]
    fn copy_as_discards_the_super_options() {
        use protocol::AmRoot;
        let euid_only = AmRoot::resolve(None, false, metadata::am_root());
        let mut config = ServerConfig::default();
        for (super_mode, fake_super) in [(None, true), (Some(true), false), (Some(false), true)] {
            config.super_mode = super_mode;
            config.fake_super = fake_super;
            config.adopt_copy_as_identity();
            assert_eq!(
                config.am_root(),
                euid_only,
                "{super_mode:?} fake={fake_super}"
            );
            assert!(!config.fake_super, "{super_mode:?}: --fake-super survived");
        }
    }

    /// options.c:664-667 - a forwarded `--no-inc-recursive` keeps a recursive
    /// sender from offering incremental recursion (compat.c:175-176).
    #[test]
    fn no_inc_recurse_refuses_incremental_recursion() {
        let mut config =
            ServerConfig::from_flag_string_and_args(ServerRole::Generator, "-r".to_owned(), vec![])
                .expect("valid flag string");
        assert!(config.allows_inc_recurse());
        config.no_inc_recurse = true;
        assert!(!config.allows_inc_recurse());
    }

    #[test]
    fn from_flag_string_and_args_with_valid_flags() {
        let result = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-vr".to_owned(),
            vec![OsString::from("/path/to/file")],
        );
        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config.role, ServerRole::Generator);
        assert_eq!(config.flag_string, "-vr");
        assert_eq!(config.args.len(), 1);
    }

    #[test]
    fn from_flag_string_and_args_accepts_empty_without_args() {
        // upstream: options.c:3460 omits the flag string when no short option
        // is set, and the server's popt parse has no slot that requires one.
        let config =
            ServerConfig::from_flag_string_and_args(ServerRole::Receiver, String::new(), vec![])
                .expect("an empty flag string is a valid server argv");
        assert_eq!(config.flags, ParsedServerFlags::default());
        assert!(config.args.is_empty());
    }

    #[test]
    fn from_flag_string_and_args_allows_empty_with_args() {
        // Daemon mode uses empty flag strings with module paths
        let result = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            String::new(),
            vec![OsString::from("module/path")],
        );
        assert!(result.is_ok());
    }

    #[test]
    fn from_flag_string_and_args_allows_whitespace_only_with_args() {
        let result = ServerConfig::from_flag_string_and_args(
            ServerRole::Receiver,
            "   ".to_owned(),
            vec![OsString::from("path")],
        );
        assert!(result.is_ok());
    }

    #[test]
    fn from_flag_string_and_args_sets_default_protocol() {
        let result = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-r".to_owned(),
            vec![OsString::from("/path")],
        );
        let config = result.unwrap();
        assert_eq!(config.protocol, ProtocolVersion::NEWEST);
    }

    #[test]
    fn from_flag_string_and_args_sets_defaults_for_optional_fields() {
        let result = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-r".to_owned(),
            vec![OsString::from("/path")],
        );
        let config = result.unwrap();
        assert!(config.connection.compression_level.is_none());
        assert!(!config.connection.client_mode);
        assert!(config.connection.filter_rules.is_empty());
    }

    #[test]
    fn from_flag_string_and_args_with_multiple_args() {
        let result = ServerConfig::from_flag_string_and_args(
            ServerRole::Receiver,
            "-rv".to_owned(),
            vec![
                OsString::from("/path/one"),
                OsString::from("/path/two"),
                OsString::from("/path/three"),
            ],
        );
        let config = result.unwrap();
        assert_eq!(config.args.len(), 3);
    }

    #[test]
    fn server_config_clone() {
        let config = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-vr".to_owned(),
            vec![OsString::from("/path")],
        )
        .unwrap();
        let cloned = config.clone();
        assert_eq!(config, cloned);
    }

    #[test]
    fn server_config_debug_includes_struct_name() {
        let config = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-r".to_owned(),
            vec![OsString::from("/path")],
        )
        .unwrap();
        let debug = format!("{config:?}");
        assert!(debug.contains("ServerConfig"));
    }

    #[test]
    fn server_config_equality() {
        let config1 = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-r".to_owned(),
            vec![OsString::from("/path")],
        )
        .unwrap();
        let config2 = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-r".to_owned(),
            vec![OsString::from("/path")],
        )
        .unwrap();
        assert_eq!(config1, config2);
    }

    #[test]
    fn server_config_inequality_on_role() {
        let config1 = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-r".to_owned(),
            vec![OsString::from("/path")],
        )
        .unwrap();
        let config2 = ServerConfig::from_flag_string_and_args(
            ServerRole::Receiver,
            "-r".to_owned(),
            vec![OsString::from("/path")],
        )
        .unwrap();
        assert_ne!(config1, config2);
    }

    #[test]
    fn server_config_inequality_on_flags() {
        let config1 = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-r".to_owned(),
            vec![OsString::from("/path")],
        )
        .unwrap();
        let config2 = ServerConfig::from_flag_string_and_args(
            ServerRole::Generator,
            "-rv".to_owned(),
            vec![OsString::from("/path")],
        )
        .unwrap();
        assert_ne!(config1, config2);
    }

    #[test]
    fn effective_backup_suffix_defaults_to_tilde() {
        let config = ServerConfig::default();
        assert_eq!(config.effective_backup_suffix(), "~");
    }

    #[test]
    fn effective_omit_dir_times_implied_by_plain_backup() {
        // upstream: options.c:2964-2965 - make_backups && !backup_dir => -1.
        let config = ServerConfig {
            flags: ParsedServerFlags {
                backup: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(config.effective_omit_dir_times());
    }

    #[test]
    fn effective_omit_dir_times_not_implied_with_backup_dir() {
        // upstream: options.c:2964 - the implication is gated on `!backup_dir`.
        let config = ServerConfig {
            flags: ParsedServerFlags {
                backup: true,
                ..Default::default()
            },
            backup_dir: Some(".backups".into()),
            ..Default::default()
        };
        assert!(!config.effective_omit_dir_times());
    }

    #[test]
    fn effective_omit_dir_times_honors_explicit_flag() {
        let config = ServerConfig {
            flags: ParsedServerFlags {
                omit_dir_times: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(config.effective_omit_dir_times());
    }

    #[test]
    fn effective_backup_suffix_empty_when_backup_dir_set() {
        // upstream: options.c:2919 - backup_suffix = backup_dir ? "" : BACKUP_SUFFIX
        let config = ServerConfig {
            backup_dir: Some(".backups".into()),
            ..Default::default()
        };
        assert_eq!(config.effective_backup_suffix(), "");
    }

    #[test]
    fn effective_backup_suffix_uses_explicit_suffix() {
        let config = ServerConfig {
            backup_suffix: Some(".bak".to_owned()),
            ..Default::default()
        };
        assert_eq!(config.effective_backup_suffix(), ".bak");
    }

    #[test]
    fn effective_backup_suffix_explicit_overrides_backup_dir_default() {
        // When both --backup-dir and --suffix are set, --suffix wins
        let config = ServerConfig {
            backup_dir: Some(".backups".into()),
            backup_suffix: Some(".old".to_owned()),
            ..Default::default()
        };
        assert_eq!(config.effective_backup_suffix(), ".old");
    }

    #[test]
    fn effective_backup_suffix_explicit_empty_with_no_backup_dir() {
        let config = ServerConfig {
            backup_suffix: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(config.effective_backup_suffix(), "");
    }

    /// Builds a `ServerConfig` with the given append flags for promotion tests.
    fn append_config(append: bool, append_verify: bool) -> ServerConfig {
        let mut config = ServerConfig::default();
        config.flags.append = append;
        config.flags.append_verify = append_verify;
        config
    }

    // upstream: options.c:3041 - every peer's parse_arguments() sets `inplace`
    // for any append_mode. The server-side halves (the `--server` argv parser
    // and the daemon's client_args parser) build this config themselves, so the
    // promotion has to land here or their sender would compute
    // `updating_basis_file` (sender.c:688) off a false `inplace` and their
    // receiver would skip the closing ftruncate (receiver.c:700).
    #[test]
    fn append_implies_inplace() {
        let mut config = append_config(true, false);
        assert!(!config.write.inplace, "precondition: parsed as append only");
        config.apply_append_implies_inplace();
        assert!(config.write.inplace);
    }

    #[test]
    fn append_implies_inplace_is_one_directional() {
        let mut config = append_config(false, false);
        config.apply_append_implies_inplace();
        assert!(
            !config.write.inplace,
            "a transfer that never asked for append must not gain inplace"
        );

        let mut explicit = append_config(false, false);
        explicit.write.inplace = true;
        explicit.apply_append_implies_inplace();
        assert!(explicit.write.inplace, "an explicit --inplace must survive");
    }

    #[test]
    fn promote_append_legacy_protocol_forces_verify() {
        // upstream compat.c:672-682 - rsync 2.6.9 (proto 29) folds the existing
        // prefix into the whole-file checksum for plain --append. Without this
        // promotion oc sends a tail-only checksum, the legacy receiver fails
        // verification, and the phase-2 redo desyncs the stream (garbage
        // sum_head). This test fails if the proto-29 promotion is dropped.
        let mut config = append_config(true, false);
        config.promote_append_mode_for_protocol(ProtocolVersion::V29);
        assert!(config.flags.append, "append must stay set");
        assert!(
            config.flags.append_verify,
            "plain --append must be promoted to --append-verify at protocol < 30"
        );
    }

    #[test]
    fn promote_append_modern_protocol_leaves_plain_append() {
        // At protocol >= 30 the peer trusts the prefix (tail-only checksum), so
        // plain --append must NOT be promoted or oc would re-sum the prefix and
        // diverge from a modern peer.
        for proto in [ProtocolVersion::V30, ProtocolVersion::V32] {
            let mut config = append_config(true, false);
            config.promote_append_mode_for_protocol(proto);
            assert!(
                !config.flags.append_verify,
                "plain --append must stay tail-only at protocol {}",
                proto.as_u8()
            );
        }
    }

    #[test]
    fn promote_append_noop_without_append() {
        // No append flag: the promotion must never invent append-verify.
        let mut config = append_config(false, false);
        config.promote_append_mode_for_protocol(ProtocolVersion::V29);
        assert!(!config.flags.append);
        assert!(!config.flags.append_verify);
    }

    #[test]
    fn promote_append_verify_already_set_is_idempotent() {
        // Explicit --append-verify already sums the prefix; promotion is a no-op.
        let mut config = append_config(true, true);
        config.promote_append_mode_for_protocol(ProtocolVersion::V29);
        assert!(config.flags.append_verify);
    }

    /// upstream: options.c:2076-2085 - `max_blength = protocol_version < 30 ?
    /// OLD_MAX_BLOCK_SIZE : MAX_BLOCK_SIZE`, so the ceiling is protocol-dependent
    /// and a value legal at protocol 29 is rejected at 30+.
    #[test]
    fn block_size_ceiling_is_protocol_dependent() {
        let at_29 = parse_block_size_arg("200000", ProtocolVersion::V29);
        assert_eq!(
            at_29
                .expect("legal below OLD_MAX_BLOCK_SIZE")
                .map(NonZeroU32::get),
            Some(200_000),
        );
        assert!(
            parse_block_size_arg("200000", ProtocolVersion::V32).is_err(),
            "200000 exceeds MAX_BLOCK_SIZE (1 << 17) at protocol >= 30",
        );
    }

    /// upstream: generator.c:811 tests `if (block_size)`, so a forwarded `0` is
    /// "unset" and must select the square-root heuristic rather than error.
    #[test]
    fn block_size_zero_means_heuristic_not_error() {
        assert_eq!(
            parse_block_size_arg("0", ProtocolVersion::V32).expect("0 is legal"),
            None,
        );
    }

    #[test]
    fn block_size_rejects_a_non_integer() {
        assert!(parse_block_size_arg("1K", ProtocolVersion::V32).is_err());
        assert!(parse_block_size_arg("", ProtocolVersion::V32).is_err());
        assert!(parse_block_size_arg("-1", ProtocolVersion::V32).is_err());
    }

    /// The field must default to `None` so a peer that never sends `-B` keeps
    /// the heuristic, byte-identical to upstream.
    #[test]
    fn block_size_defaults_to_none() {
        assert_eq!(ServerConfig::default().block_size, None);
    }
}
