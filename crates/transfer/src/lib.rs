#![deny(unsafe_code)]
#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
#![cfg_attr(not(test), warn(clippy::unwrap_used))]
#![cfg_attr(docsrs, feature(doc_cfg))]
//! Transfer coordination between sender, receiver, and generator roles.
//!
//! This crate provides the server-side entry points for `--server` mode,
//! handling both Receiver and Generator roles as negotiated with the client.
//! It implements the rsync delta transfer algorithm with full protocol 33
//! compatibility, SIMD-accelerated checksums, and metadata preservation.
//!
//! # Architecture
//!
//! The transfer engine is structured around a pipeline of protocol phases:
//!
//! ```text
//! ┌────────────┐    ┌────────────┐    ┌────────────┐    ┌──────────────┐
//! │ Handshake  │───▶│  Protocol  │───▶│  Multiplex │───▶│  Role-based  │
//! │ (version)  │    │   Setup    │    │ Activation │    │  Transfer    │
//! └────────────┘    └────────────┘    └────────────┘    └──────────────┘
//!    handshake          setup           writer/reader     generator or
//!    module             module          modules           receiver
//! ```
//!
//! 1. **Handshake** ([`handshake`]) - Binary or legacy ASCII protocol version exchange
//! 2. **Protocol Setup** ([`setup`]) - Compatibility flags, checksum/compression negotiation, seed exchange
//! 3. **Multiplex Activation** - Output stream wrapped for protocol-framed I/O
//! 4. **Role Dispatch** - [`GeneratorContext`] (sender) or [`ReceiverContext`] (receiver) runs the transfer
//!
//! Within a transfer, the receiver uses a **request pipeline** ([`pipeline`]) to overlap
//! signature generation and delta application with network I/O.
//!
//! # Key Modules
//!
//! - [`setup`] - Protocol compatibility exchange, capability negotiation, and seed exchange.
//! - [`generator`] - Generator role: walks the file tree, sends the file list, reads
//!   signatures, generates and transmits delta streams.
//! - [`receiver`] - Receiver role: receives the file list, produces signatures from basis
//!   files, receives delta streams, applies them, and commits metadata.
//! - [`delta_apply`] - Applies a delta stream to a basis file to reconstruct the target,
//!   mirroring upstream `receiver.c:receive_data()`.
//! - [`map_file`] - Memory-mapped file abstraction used to provide basis-file data during
//!   signature generation and delta application without copying.
//! - [`transfer_ops`] - Per-file transfer helpers shared between pipelined request handling
//!   and single-file transfer paths.
//! - [`pipeline`] - Bounded-concurrency request pipeline that overlaps network I/O with
//!   signature and delta processing, reducing per-file round-trip latency.
//! - [`disk_commit`] - SPSC disk-commit channel that decouples network receives from disk
//!   writes. The network thread enqueues completed delta buffers; a dedicated disk thread
//!   drains the queue and commits files, preventing disk latency from stalling the wire.
//!
//! # Wire Protocol and Pipelining
//!
//! Multiplex framing (`MSG_DATA`, `MSG_ERROR`, `MSG_INFO`, `MSG_IO_ERROR`) is activated
//! after the raw-mode setup exchange. The receiver role activates multiplex input once
//! the filter list has been read. All subsequent I/O travels through the framed stream,
//! allowing out-of-band error messages to be interleaved with data.
//!
//! The [`pipeline`] module maintains a sliding window of in-flight file requests so the
//! receiver can issue the next signature before the current delta arrives, keeping both
//! the network and disk busy. The [`disk_commit`] SPSC channel ensures that disk writes
//! never block the network reader: the consumer thread calls `fsync` and renames temp
//! files while the producer continues receiving the next delta over the wire.
//!
//! # Roles
//!
//! The server can operate in two roles, selected by [`ServerRole`]:
//!
//! ## Receiver Role
//!
//! Managed by [`ReceiverContext`]. The receiver:
//! 1. Receives file list from the generator (sender)
//! 2. For each file: generates a signature from the local basis file
//! 3. Receives delta operations from the generator
//! 4. Applies the delta to reconstruct the file atomically via a temporary file
//! 5. Applies metadata (permissions, timestamps, ownership)
//!
//! ## Generator Role
//!
//! Managed by [`GeneratorContext`]. The generator:
//! 1. Walks the local filesystem and builds a file list
//! 2. Sends the file list to the receiver (client)
//! 3. For each file: receives a signature from the receiver
//! 4. Generates delta operations (copy references + literal data)
//! 5. Sends the delta stream to the receiver
//!
//! # Entry Points
//!
//! - [`run_server_stdio`] - Full server lifecycle over stdin/stdout (handshake + transfer)
//! - [`run_server_with_handshake`] - Transfer with a pre-negotiated handshake (daemon mode)
//!
//! # Delta Transfer Details
//!
//! For a comprehensive guide to how the delta transfer algorithm works, see the
//! [`delta_transfer`] module documentation.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

#[cfg(feature = "tracing")]
use tracing::instrument;

/// Converts an [`InvalidTransition`] into an [`io::Error`].
///
/// Invalid FSM transitions indicate a logic error in the transfer orchestration -
/// the caller tried to advance through phases in the wrong order. Mapped to
/// `InvalidData` because the orchestration state is inconsistent.
pub(crate) fn fsm_error(err: transfer_state::InvalidTransition) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

/// Classifies a peer-disconnect error so post-goodbye flushes can tolerate it.
///
/// Re-exported from the generator role so the receiver role can share the
/// same predicate when flushing buffered NDX_DONE frames after the goodbye
/// handshake. Mirrors upstream's tolerant treatment of socket teardown after
/// the final exchange.
pub(crate) fn is_early_close_error(e: &io::Error) -> bool {
    generator::is_early_close_error(e)
}

pub mod config;
pub mod delta_apply;
pub mod delta_config;
pub mod delta_transfer;
pub mod error;
mod error_exit;
pub mod flags;
mod flist_banner;
pub mod fork_point;
pub(crate) mod full_fname;
pub mod generator;
pub mod handshake;
pub mod iobuf;
mod reader;
pub mod receiver;
pub mod role;
pub(crate) mod role_trailer;
/// Re-export of the shared traversal clamp, which now lives in `filters`
/// alongside `clean_fname` so the CLI and the daemon can reach the same rule.
/// Kept as a path here because this crate's own call sites (and the daemon's)
/// name it as `transfer::sanitize_path`.
pub use filters::sanitize_path;
pub mod server_argv;
pub mod setup;
pub mod shared;
pub mod symlink_safety;
pub mod temp_cleanup;
pub mod temp_guard;
pub mod writer;

mod parallel_io;

pub mod adaptive_buffer;
pub mod constants;
pub mod disk_commit;
pub mod map_file;
pub mod pipeline;
pub mod progress;
#[cfg(unix)]
pub(crate) mod robust_rename;
pub mod token_buffer;
pub mod token_reader;
pub mod transfer_ops;
pub mod transfer_state;

pub use self::adaptive_buffer::{
    AdaptiveTokenBuffer, HUGE_BUFFER_SIZE, HUGE_FILE_THRESHOLD, LARGE_BUFFER_SIZE,
    MEDIUM_BUFFER_SIZE, MEDIUM_FILE_THRESHOLD, SMALL_BUFFER_SIZE, SMALL_FILE_THRESHOLD,
    adaptive_buffer_size, adaptive_token_capacity, adaptive_writer_capacity,
};
pub use self::config::{
    BuilderError, FileSelectionConfig, ReferenceDirectory, ReferenceDirectoryKind, ServedRoot,
    ServerConfig, ServerConfigBuilder,
};
pub use self::delta_config::DeltaGeneratorConfig;
pub use self::error_exit::{ExitWaitFailure, receiver_reads_on, split_exit_wait};
pub use self::flags::{InfoFlags, NumericIds, ParseFlagError, ParsedServerFlags};
pub use self::fork_point::ForkPoint;
pub use self::generator::{FilesFromBaseError, GeneratorContext, GeneratorStats, io_error_flags};
pub use self::handshake::{
    HandshakeResult, IoTimeoutReapply, VersionExchangeError, VersionExchangeStep,
    perform_handshake, perform_handshake_with_max, perform_legacy_handshake,
    perform_server_handshake,
};
pub use self::iobuf::{PeerWriteError, TimeoutExpired};
pub use self::reader::RemoteExitError;
pub use self::receiver::{
    BackupDirRefusal, DestRootMkdirError, DestRootSelectError, ListOnlyEntry, OptionsRejected,
    ReceiverContext, ReplayStreamError, ReplayStreamFault, SelectStep, SumHead, TransferStats,
    check_backup_dir,
};
pub use self::role::ServerRole;
pub use self::setup::SafeReadError;
pub use self::shared::{ChecksumFactory, TransferDeadline};
pub use self::temp_cleanup::cleanup_stale_temp_files;
pub use self::writer::{CountingWriter, MsgInfoSender, ServerWriter, shutdown_send_side};
pub use parallel_io::{
    DEFAULT_DELETION_THRESHOLD, DEFAULT_METADATA_THRESHOLD, DEFAULT_SIGNATURE_THRESHOLD,
    DEFAULT_STAT_THRESHOLD, ParallelOp, ParallelThresholds,
};
pub use pipeline::{
    DEFAULT_PIPELINE_WINDOW, MAX_PIPELINE_WINDOW, MIN_PIPELINE_WINDOW, PendingTransfer,
    PipelineConfig, PipelineState,
};
pub use progress::{
    DaemonFileLog, DaemonLogRow, ItemizeCallback, ItemizeRow, OwnedItemizeRow, SharedDaemonLog,
    TransferProgressCallback, TransferProgressEvent,
};
pub use transfer_state::{InvalidTransition, TransferPhase, TransferPipeline};

/// Batch recording configuration for protocol stream teeing.
///
/// When provided to `run_server_with_handshake`, enables post-demux (reader) or
/// pre-mux (writer) protocol stream recording to a batch file. The transfer crate
/// has no dependency on the batch crate - this struct uses generic trait objects.
///
/// upstream: `io.c:start_write_batch()` activates `write_batch_monitor_in` (receiver)
/// or `write_batch_monitor_out` (sender) after writing the batch header.
pub struct BatchRecording {
    /// Callback invoked after `setup_protocol` with negotiated values.
    ///
    /// Receives (protocol_version, compat_flags, checksum_seed) so the caller can
    /// write the batch header with the correct negotiated values.
    pub on_setup_complete:
        Box<dyn FnOnce(i32, Option<protocol::CompatibilityFlags>, i32) -> io::Result<()> + Send>,
    /// Recorder for the multiplex layer. Receives demuxed data (reads) or
    /// pre-mux data (writes) depending on `is_sender`.
    pub recorder: Arc<Mutex<dyn Write + Send>>,
    /// True when the local side is the sender (tee outgoing data via writer).
    /// False for receiver (tee incoming data via reader).
    pub is_sender: bool,
}

#[cfg(test)]
mod tests;

/// Statistics returned from server execution, tagged by role.
///
/// After [`run_server_stdio`] or [`run_server_with_handshake`] completes,
/// the caller can inspect this enum to obtain role-specific transfer metrics.
#[derive(Debug, Clone)]
pub enum ServerStats {
    /// Statistics from a receiver transfer (files received, bytes transferred, etc.).
    Receiver(TransferStats),
    /// Statistics from a generator transfer (files sent, bytes transferred, etc.).
    Generator(GeneratorStats),
}

/// Result type for the top-level server entry points.
///
/// On success, contains [`ServerStats`] with role-specific transfer metrics.
/// On failure, contains the [`io::Error`] that caused the transfer to abort.
pub type ServerResult = io::Result<ServerStats>;

/// Maps a user-supplied [`compress::zlib::CompressionLevel`] to the raw i32
/// upstream stores in `do_compression_level` and renders in the NSTR compress
/// summary. upstream: token.c:init_compression_level() - zlib range 0..=9.
fn compression_level_to_i32(level: compress::zlib::CompressionLevel) -> i32 {
    use compress::zlib::CompressionLevel;
    match level {
        CompressionLevel::None => 0,
        CompressionLevel::Fast => 1,
        CompressionLevel::Default => 6,
        CompressionLevel::Best => 9,
        CompressionLevel::Precise(n) => i32::from(n.get()),
        // upstream: token.c:73 - preserve zstd's negative "fast" levels.
        CompressionLevel::PreciseSigned(v) => v,
    }
}

/// Reports whether a daemon client's verbatim argv carries `-z` (CPRES_ZLIB)
/// in a single-letter flag cluster.
///
/// Each cluster goes through [`ParsedServerFlags::parse`], which stops at the
/// first `e`: popt binds the rest of the cluster as the `-e` value, so a `z`
/// among the capability letters is not the compress option.
// upstream: options.c:server_options() - `z` (options.c:3452) precedes the
// `e` + capability letters that maybe_add_e_option() (options.c:3770) appends.
fn client_args_request_zlib(args: &[String]) -> bool {
    args.iter()
        .filter(|arg| arg.starts_with('-') && !arg.starts_with("--"))
        .any(|arg| ParsedServerFlags::parse(arg).is_ok_and(|flags| flags.compress))
}

/// Reports whether `--compress-level` turns the negotiated codec off, mirroring
/// the `do_compression_level == off_level` branch of `init_compression_level()`
/// (`token.c:93-98`).
///
/// Upstream calls `init_compression_level()` from `parse_compress_choice(1)`
/// (`compat.c:856`), which runs *after* `negotiate_the_strings()`
/// (`compat.c:845`) has selected the codec. Only then is the meaning of a raw
/// level known: zlib/zlibx have `off_level == Z_NO_COMPRESSION` (`0`), so a
/// literal `0` sets `do_compression = CPRES_NONE`; zstd/lz4 have
/// `off_level == CLVL_NOT_SPECIFIED` and map a literal `0` to their default
/// level, so they never disable via `--compress-level`.
///
/// A pinned `compress_choice` takes the same path: `parse_compress_choice(0)`
/// at option parse never calls `init_compression_level()`.
///
/// - `compression_level` - the raw `do_compression_level`, `CLVL_NOT_SPECIFIED`
///   when `--compress-level` was not supplied (nothing to resolve).
///
/// Returns `true` only when the level lands on the negotiated codec's
/// `off_level`, i.e. zlib/zlibx at level `0`.
fn negotiated_level_disables_compression(
    compression_level: i32,
    negotiated: protocol::CompressionAlgorithm,
) -> bool {
    if compression_level == protocol::nstr::CLVL_NOT_SPECIFIED {
        return false;
    }
    // Reuse the single per-codec clamp (`token.c:55-104`): `off_level` is the only
    // level it maps to "no compression" (`None`), which for the build-supported
    // codecs is exactly zlib/zlibx at `0`.
    matches!(
        negotiated.to_compress_algorithm(),
        Ok(Some(codec)) if codec.clamp_level(compression_level).is_none()
    )
}

/// Reports whether the receiver wants the transfer's filter list on the wire.
///
/// Upstream computes this identical predicate in both `send_filter_list()` (the
/// client that transmits the list) and `recv_filter_list()` (the peer that reads
/// it); keeping it in one place guarantees the two ends stay in lockstep, so a
/// list is never half-sent. `--prune-empty-dirs` always needs the list;
/// otherwise it is needed only for `--delete`, and then suppressed under
/// `--delete-excluded` on a legacy peer because protocol < 29 cannot encode the
/// sender-side modifier that keeps excluded entries deletable.
///
/// # Upstream Reference
///
/// `exclude.c:1966-1967` / `exclude.c:1995-1996` -
/// `receiver_wants_list = prune_empty_dirs || (delete_mode && (!delete_excluded || protocol_version >= 29))`
pub(crate) const fn receiver_wants_filter_list(
    prune_empty_dirs: bool,
    delete_mode: bool,
    delete_excluded: bool,
    protocol: protocol::ProtocolVersion,
) -> bool {
    prune_empty_dirs || (delete_mode && (!delete_excluded || protocol.as_u8() >= 29))
}

/// Reports whether a client puts its filter list on the wire.
///
/// A receiving client always sends it, because the remote sender always reads
/// one. A sending client applies its excludes locally and sends the list only
/// when the remote receiver reads it ([`receiver_wants_filter_list`]), so the
/// client's `prune_empty_dirs`, `delete` and `delete_excluded` must mirror the
/// options it forwarded: a mismatch leaves the receiver parsing the file list
/// as a rule length (`buffer overflow: recv_rules`, code 22) or stalls it.
/// A server never sends a list.
///
/// # Upstream Reference
///
/// - `exclude.c:1964-1969` - `send_filter_list()`: `f_out = -1` when
///   `local_server || (am_sender && !receiver_wants_list)`.
/// - `exclude.c:1991-2003` - `recv_filter_list()`: the server reads when
///   `am_sender || receiver_wants_list`.
pub(crate) fn client_sends_filter_list(
    config: &ServerConfig,
    protocol: protocol::ProtocolVersion,
) -> bool {
    if !config.connection.client_mode {
        return false;
    }
    match config.role {
        ServerRole::Generator => receiver_wants_filter_list(
            config.flags.prune_empty_dirs,
            config.flags.delete,
            config.deletion.delete_excluded,
            protocol,
        ),
        ServerRole::Receiver => true,
    }
}

/// Reports whether a single wire filter rule is transmitted to the peer.
///
/// Mirrors the elision performed by upstream `send_rules()`: a rule restricted to
/// the local side is applied here and never reaches the peer, and under
/// `--delete-excluded` a no-prefixes per-directory merge (`:-`/`:+`) is elided
/// from a push (the sender applies it locally) while still crossing the wire on a
/// pull. Explicitly-sided merges (`:s-`/`:r-`) carry their side flag and are
/// handled by the side-local check, so the no-prefix branch never adds a spurious
/// `s` modifier - upstream `parse_rule_tok()` deliberately spares per-directory merges
/// from the implicit sender-side flip.
///
/// CVS rules produced by `-C`/`--cvs-exclude` follow a separate gate: upstream's
/// `send_filter_list()` adds them to the transmitted list only on a sending
/// client (`am_sender`), and adds the `:C` per-directory merge only when the
/// negotiated protocol is >= 29; on a receiving client they are appended after
/// `send_rules()` and never cross the wire. The `-C` flag is forwarded to the
/// peer in argv, so the peer regenerates them locally - transmitting them on a
/// pull would be redundant and non-upstream, and emitting `:C` on a legacy peer
/// would abort with "filter rules are too modern".
///
/// # Upstream Reference
///
/// `exclude.c:1923-1932` (`send_rules`); `exclude.c:1478-1481` (`parse_rule_tok`);
/// `exclude.c:1971-1988` (`send_filter_list`, the CVS role/protocol gate).
fn wire_rule_crosses_wire(
    rule: &protocol::filters::FilterRuleWireFormat,
    client_is_sender: bool,
    delete_excluded: bool,
    protocol: protocol::ProtocolVersion,
) -> bool {
    if rule.cvs_origin {
        // upstream: exclude.c:1971 send_filter_list() - `if (cvs_exclude && am_sender)`
        // adds the `-C` rules before send_rules(); a receiving client adds them
        // only afterwards (exclude.c:1982-1987), so they never cross the wire.
        if !client_is_sender {
            return false;
        }
        // upstream: exclude.c:1972 send_filter_list() - the `:C` per-directory
        // merge is added to the transmitted list only when protocol_version >= 29;
        // on a legacy peer it is kept local (exclude.c:1983-1984) instead.
        if matches!(rule.rule_type, protocol::filters::RuleType::DirMerge)
            && protocol.uses_old_prefixes()
        {
            return false;
        }
    }
    // upstream: exclude.c:1924-1934 - a rule naming only this side is
    // LOCAL_RULE and stays home; naming both sides cancels the elision.
    if rule.sender_side != rule.receiver_side {
        return rule.sender_side != client_is_sender;
    }
    !(client_is_sender
        && delete_excluded
        && !rule.receiver_side
        && (!matches!(rule.rule_type, protocol::filters::RuleType::DirMerge) || rule.no_prefixes))
}

/// Fatal diagnostic emitted when a filter rule cannot be represented on a
/// pre-30 peer's wire, matching upstream `send_rules()` byte-for-byte
/// (exclude.c:1945). oc's error layer appends the standard `(code 2) at ...`
/// trailer, mirroring upstream's `exclude.c(1926) [sender=<ver>]`.
pub(crate) const TOO_MODERN_FILTER_RULES_MSG: &str =
    "filter rules are too modern for remote rsync.";

/// Reports whether the transmitted filter list is too modern for the peer and
/// the transfer must abort, mirroring upstream `send_rules()`.
///
/// Upstream `get_rule_prefix()` (exclude.c:1892-1896) returns NULL for a
/// perishable rule when building the wire form (`for_xfer`) at a protocol below
/// 30 **and** the local side is the sender: the pre-30 wire has no `p` modifier,
/// so the rule cannot be represented. `send_rules()` (exclude.c:1943-1947)
/// treats that NULL as fatal - it prints "filter rules are too modern for remote
/// rsync." and calls `exit_cleanup(RERR_PROTOCOL)` (exit code 2) rather than
/// silently dropping the rule. A receiver at a pre-30 protocol instead omits the
/// `p` char and keeps the rule (the `else if (am_sender)` guard at
/// exclude.c:1895 does not fire), so this predicate never aborts on a pull.
///
/// The check runs over `wire_rules` - the rules that survive
/// [`wire_rule_crosses_wire`] - because those are exactly the rules that reach
/// `get_rule_prefix()` in upstream's loop; a rule elided as local (LOCAL_RULE)
/// never triggers the NULL return.
///
/// # Upstream Reference
///
/// `exclude.c:1892-1896` (`get_rule_prefix`, the NULL return); `exclude.c:1943-1947`
/// (`send_rules`, the fatal abort).
fn perishable_rules_too_modern(
    wire_rules: &[protocol::filters::FilterRuleWireFormat],
    client_is_sender: bool,
    protocol: protocol::ProtocolVersion,
) -> bool {
    client_is_sender
        && !protocol.supports_perishable_modifier()
        && wire_rules.iter().any(|rule| rule.perishable)
}

/// Reports whether any rule that crosses the wire is unrepresentable at the
/// negotiated protocol, so the client must abort before transferring.
///
/// Extends [`perishable_rules_too_modern`] with the other NULL returns of
/// upstream `get_rule_prefix()` below protocol 29: a per-directory merge or any
/// modifier byte overflows `legal_len = 1` ([`protocol::filters::build_rule_prefix`]),
/// and a sending client under `--delete-excluded` writes `r` for a
/// receiver-side rule, which overflows too. A clear rule is skipped: upstream
/// empties the list at parse time (`exclude.c:1467-1473`), so `!` never reaches
/// `get_rule_prefix()`.
///
/// # Upstream Reference
///
/// `exclude.c:1844-1905` (`get_rule_prefix`, NULL at :1853, :1896, :1899);
/// `exclude.c:1941-1946` (`send_rules`, the fatal abort).
fn filter_rules_too_modern(
    wire_rules: &[protocol::filters::FilterRuleWireFormat],
    client_is_sender: bool,
    delete_excluded: bool,
    protocol: protocol::ProtocolVersion,
) -> bool {
    use protocol::filters::RuleType;

    if perishable_rules_too_modern(wire_rules, client_is_sender, protocol) {
        return true;
    }
    if !protocol.uses_old_prefixes() {
        return false;
    }
    wire_rules.iter().any(|rule| {
        if matches!(rule.rule_type, RuleType::Clear) {
            return false;
        }
        // upstream: exclude.c:1888-1891 - `r` is written below protocol 29 only
        // for a --delete-excluded sender; a protect/risk rule carries
        // FILTRULE_RECEIVER_SIDE implicitly.
        let writes_receiver_side = client_is_sender
            && delete_excluded
            && (rule.receiver_side || matches!(rule.rule_type, RuleType::Protect | RuleType::Risk));
        writes_receiver_side || protocol::filters::build_rule_prefix(rule, protocol).is_none()
    })
}

/// Runs a client's half of upstream `send_filter_list()`.
///
/// Every rule that would cross the wire is validated against the negotiated
/// protocol whether or not the list is transmitted: upstream `send_rules()`
/// checks `get_rule_prefix()` before its `f_out < 0` skip, and a sending client
/// the receiver wants no list from still runs it with `f_out = -1`. So a
/// protocol 28 push carrying a per-directory merge (`-F`) aborts with
/// `filter rules are too modern for remote rsync.` even without `--delete`.
/// The list itself is written only when `send` is set.
///
/// `send_rules()` elides a rule that applies to the local side only (and,
/// under `--delete-excluded`, a no-prefix per-directory merge on a push) so the
/// peer never sees it - see [`wire_rule_crosses_wire`]. The local deletion
/// chain reads the unfiltered rules, so the elision changes only the bytes
/// placed on the wire.
///
/// # Upstream Reference
///
/// - `exclude.c:1908-1961` - `send_rules()`: elision, then the fatal
///   `get_rule_prefix()` NULL check, then `if (f_out < 0) continue`.
/// - `exclude.c:1964-1976` - `send_filter_list()`: `f_out = -1` when
///   `am_sender && !receiver_wants_list`, yet `send_rules()` still runs.
fn send_client_filter_list<W: Write>(
    writer: &mut W,
    rules: &[protocol::filters::FilterRuleWireFormat],
    client_is_sender: bool,
    delete_excluded: bool,
    protocol: protocol::ProtocolVersion,
    send: bool,
) -> io::Result<()> {
    let wire_rules: Vec<protocol::filters::FilterRuleWireFormat> = rules
        .iter()
        .filter(|rule| wire_rule_crosses_wire(rule, client_is_sender, delete_excluded, protocol))
        .map(|rule| {
            let mut rule = rule.clone();
            // upstream: compat.c:828-832 - the implied relative --partial-dir
            // exclude is perishable only for a receiver or at protocol >= 30,
            // so a pre-30 sender sends it as a plain directory exclude.
            if rule.implied_partial_dir {
                rule.perishable = !client_is_sender || protocol.supports_perishable_modifier();
            }
            // upstream: exclude.c:1498-1500 get_cvs_excludes() - the built-in
            // default_cvsignore() list is perishable only at protocol >= 30.
            // It is parsed from send_filter_list() once the protocol is known
            // (exclude.c:1971-1974), so a pre-30 `-C` push sends plain excludes.
            // oc builds the list before negotiation; drop the flag here.
            if rule.cvs_origin && !protocol.supports_perishable_modifier() {
                rule.perishable = false;
            }
            rule
        })
        .collect();
    if filter_rules_too_modern(&wire_rules, client_is_sender, delete_excluded, protocol) {
        // upstream: exclude.c:1944-1946 send_rules() - exit_cleanup(RERR_PROTOCOL).
        return Err(protocol::protocol_violation(TOO_MODERN_FILTER_RULES_MSG));
    }
    if send {
        protocol::filters::write_filter_list(writer, &wire_rules, protocol)?;
        writer.flush()?;
    }
    Ok(())
}

/// Determines whether the output stream should use multiplexed framing.
///
/// Upstream rsync activates multiplex output differently depending on
/// the execution context:
///
/// - **Server mode** (`--server`): always for protocol >= 23 (main.c:1423-1424).
/// - **Client sender** (push): always for protocol >= 30 (main.c:1496-1497).
/// - **Client receiver** (pull): when `need_messages_from_generator` is set
///   (main.c:1540-1541). Upstream sets this unconditionally for protocol >= 30
///   (compat.c:813), so the client always activates multiplex output for pull.
fn requires_multiplex_output(
    client_mode: bool,
    _role: ServerRole,
    protocol: protocol::ProtocolVersion,
    _compat_flags: Option<protocol::CompatibilityFlags>,
) -> bool {
    if client_mode {
        // upstream: the sender activates multiplex output at protocol >= 30
        // (main.c:1496) and the receiver when need_messages_from_generator is
        // set (main.c:1540), which is unconditional for protocol >= 30
        // (compat.c:813).
        protocol.supports_generator_messages()
    } else {
        protocol.supports_multiplex_io()
    }
}

/// Builds the limiter that paces what this side writes to its peer: file data as
/// the sender, requests and block checksums as the receiving side.
///
/// The receiving side is limited only where its connection `can_poll`. It is one
/// process here and two in rsync, whose receiver goes on reading at full speed
/// while the generator waits for the limit. On a connection that blocks, that
/// wait would hold up the file data, so its few writes go out unlimited there.
///
/// # Upstream Reference
///
/// - `options.c:3026-3028`, `io.c:1022-1023,1049-1050` - each write is clamped to
///   `bwlimit_writemax`, then `sleep_for_bwlimit(n)`.
/// - `main.c:1176` - the forked receiver, which writes nothing to the peer, turns
///   the limit off; the generator goes on with it (`main.c:1254`).
fn bandwidth_limiter(config: &ServerConfig, can_poll: bool) -> Option<bandwidth::BandwidthLimiter> {
    if config.role == ServerRole::Receiver && !can_poll {
        return None;
    }
    let components = config.connection.bwlimit?;
    let rate = components.rate()?;
    Some(bandwidth::BandwidthLimiter::new(rate))
}

/// Executes the native server entry point over standard I/O.
///
/// The implementation performs the protocol handshake before dispatching to the
/// role-specific handler. The receiver role receives file lists and deltas from
/// the client, while the generator role sends file lists and deltas to the client.
///
/// # Returns
///
/// Returns `ServerStats` on successful transfer, or an error if handshake or transfer fails.
///
/// # Errors
///
/// Returns an error if:
/// - The protocol handshake fails (incompatible version or I/O error)
/// - Reading from or writing to the streams fails
/// - The receiver or generator role encounters a transfer error
///
/// `fork_point` is marked when a receiving server crosses upstream's
/// receiver/generator fork, so the caller can name the process that reports a
/// failure. `fatal_report` renders the cause and trailer of a fatal failure,
/// which go out ahead of the `MSG_ERROR_EXIT` frame (see
/// [`ServerTransferHooks`]).
#[cfg_attr(feature = "tracing", instrument(skip(stdin, stdout, progress, fork_point, fatal_report), fields(role = ?config.role)))]
pub fn run_server_stdio<'p>(
    config: ServerConfig,
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    progress: Option<&'p mut dyn TransferProgressCallback>,
    fork_point: Option<Arc<ForkPoint>>,
    fatal_report: Option<&'p FatalReport>,
) -> ServerResult {
    let handshake = server_stdio_handshake(&config, stdin, stdout)?;
    run_server_with_handshake_adopting(
        config,
        handshake,
        stdin,
        stdout,
        ServerTransferHooks {
            progress,
            fork_point,
            fatal_report,
            ..ServerTransferHooks::default()
        },
    )
}

/// [`run_server_stdio`] over the process's own standard input and output
/// descriptors, which the transport core polls together (upstream:
/// main.c:1418-1419 sets both non-blocking for perform_io()).
///
/// Windows cannot poll them, so there a thread ends the calls that last too long.
///
/// `stdin` and `stdout` are handles on descriptors 0 and 1. Every byte from
/// the version exchange on crosses the one transport core, so `--timeout`
/// bounds the handshake as well as the transfer (upstream: io.c:341
/// safe_read() checks it too).
///
/// # Errors
///
/// As [`run_server_stdio`], plus the error switching the descriptors to
/// non-blocking mode, or of starting a thread on Windows.
///
/// `fatal_report` renders a fatal failure's lines; it is called only when the
/// server frames its error lines for the client, which then replace the
/// caller's own stderr report.
///
/// `give_up` is for Windows, see [`GiveUp`].
#[cfg(any(unix, windows))]
pub fn run_server_fds<'p>(
    config: ServerConfig,
    stdin: std::fs::File,
    stdout: std::fs::File,
    progress: Option<&'p mut dyn TransferProgressCallback>,
    fork_point: Option<Arc<ForkPoint>>,
    fatal_report: Option<&'p FatalReport<'p>>,
    give_up: GiveUp,
) -> ServerResult {
    let timeout = iobuf::IoTimeout::new(
        config.connection.io_timeout.map(u64::from),
        io_timeout_who(config.role),
    );
    #[cfg(unix)]
    let transport = {
        // A call on a polled descriptor never blocks.
        drop(give_up);
        Box::new(fast_io::transport::FdTransport::pair(stdin, stdout)?)
    };
    #[cfg(windows)]
    let transport = {
        let limits = timeout.call_limits();
        let who = io_timeout_who(config.role);
        let fork_point = fork_point.clone();
        let give_up = move || {
            let idle = limits.map(|limits| limits.write).unwrap_or_default();
            give_up(iobuf::expired(who, fork_point.as_deref(), idle));
        };
        fast_io::transport::over_files(stdin, stdout, limits, give_up)?
    };
    let core = iobuf::Core::new(transport, Vec::new(), timeout);
    let handshake = server_stdio_handshake(
        &config,
        &mut iobuf::CoreReader::new(&core),
        &mut iobuf::CoreWriter::new(&core),
    )?;
    run_server_on_core(
        config,
        handshake,
        core,
        ServerTransferHooks {
            progress,
            fork_point,
            fatal_report,
            ..ServerTransferHooks::default()
        },
    )
}

/// The role name `--timeout` reports, as upstream's who_am_i() does before the
/// receiver side forks (upstream: rsync.c:1078-1081).
fn io_timeout_who(role: ServerRole) -> &'static str {
    match role {
        ServerRole::Generator => "sender",
        ServerRole::Receiver => "Receiver",
    }
}

/// A client takes its `--copy-as` identity before it touches the destination:
/// the receiver before its filter list, the sender after it and before its
/// file list. Every refusal exits `RERR_SYNTAX`; a switch resets `am_root`
/// to the new uid's verdict.
///
/// upstream: main.c:1511, main.c:1546 - `become_copy_as_user()` in `client_run()`
fn become_copy_as_client(config: &mut ServerConfig) -> io::Result<()> {
    let Some(spec) = config.connection.copy_as.as_deref() else {
        return Ok(());
    };
    let who = io_timeout_who(config.role);
    metadata::become_copy_as_user(spec, who)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    config.adopt_copy_as_identity();
    Ok(())
}

/// The `--server` side of the version exchange over standard I/O.
fn server_stdio_handshake(
    config: &ServerConfig,
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
) -> io::Result<HandshakeResult> {
    // upstream: compat.c:608-610 - the non-local server reconciles the client's
    // pre-release subprotocol (carried in its `-e` capability string) before it
    // writes its protocol version. For a stock release peer this is a no-op and
    // the version exchange is byte-identical to a plain `perform_handshake`.
    let protocol_version = config
        .protocol_arg
        .unwrap_or_else(|| i32::from(protocol::ProtocolVersion::NEWEST.as_u8()));
    let mut handshake =
        perform_server_handshake(stdin, stdout, &config.flag_string, protocol_version)?;
    // upstream: options.c:2991 - the server's own `parse_arguments()` run over
    // the argv the client forwarded ends in `set_io_timeout(io_timeout)`, so a
    // `--timeout=N` on the client arms this process too. The CLI's server-mode
    // parser lands the value in `connection.io_timeout`; carrying it onto the
    // handshake is what makes the generator/sender emit keep-alives at
    // `ceil(N/2)`. Without a forwarded `--timeout` this stays `None` and the
    // wire is unchanged.
    handshake.io_timeout = config.connection.io_timeout.map(u64::from);
    Ok(handshake)
}

/// Executes the native server with a pre-negotiated protocol version.
///
/// This variant is used when the handshake has already been performed (e.g., by
/// the daemon after module authentication). The caller provides the negotiated
/// `HandshakeResult` and this function dispatches directly to the role handler.
///
/// # Returns
///
/// Returns `ServerStats` on successful transfer, or an error if transfer fails.
///
/// # Errors
///
/// Returns an error if:
/// - Protocol setup fails (compat flags exchange or capability negotiation)
/// - Flushing the output stream fails before multiplex activation
/// - Filter list writing fails (in client mode)
/// - Multiplex activation fails
/// - Sending the MSG_IO_TIMEOUT message fails (for daemon mode)
/// - The receiver or generator role encounters a transfer error
pub fn run_server_with_handshake<W: Write>(
    config: ServerConfig,
    handshake: HandshakeResult,
    stdin: &mut dyn Read,
    stdout: W,
    progress: Option<&mut dyn TransferProgressCallback>,
    batch: Option<BatchRecording>,
    itemize: Option<&mut dyn ItemizeCallback>,
) -> ServerResult {
    // Default entry: no daemon-advertised I/O-timeout adoption. Only the client
    // receiver of a daemon transfer supplies a re-apply hook, via
    // `run_server_with_handshake_adopting`.
    run_server_with_handshake_adopting(
        config,
        handshake,
        stdin,
        stdout,
        ServerTransferHooks {
            progress,
            batch,
            itemize,
            io_timeout_reapply: None,
            daemon_log: None,
            bytes_read: None,
            fork_point: None,
            fatal_report: None,
        },
    )
}

/// Daemon module-log hook plus the module-format facts the transfer engine
/// needs to gate it.
///
/// Supplied by the daemon (via [`ServerTransferHooks`]) whenever it has a log
/// sink. Diagnostics reach the sink regardless of `transfer logging`, since
/// upstream's `rwrite()` logs on `am_daemon` alone (`log.c:588`); per-entry
/// rows are collected only when `transfer_logging` is set. `format_has_i`
/// mirrors upstream's `logfile_format_has_i` (`clientserver.c:866`): the daemon
/// logs non-transfer items (dirs, up-to-date files) only when the `log format`
/// contains a `%i` escape, while transferred files are always logged.
pub struct DaemonLog {
    /// Whether the module has `transfer logging = yes`.
    pub transfer_logging: bool,
    /// Whether the module's `log format` contains a `%i` escape.
    pub format_has_i: bool,
    /// Writer that renders each daemon-log line as the transfer reaches it.
    pub log: SharedDaemonLog,
}

/// Optional side-channels for a server transfer.
///
/// Groups the per-transfer callbacks and hooks so the entry point stays within
/// a reasonable argument count: live progress, batch recording, the push
/// itemize callback, and the client-receiver I/O-timeout re-apply hook.
#[derive(Default)]
pub struct ServerTransferHooks<'p, 'i> {
    /// Live per-file progress callback.
    pub progress: Option<&'p mut dyn TransferProgressCallback>,
    /// Batch recording sink for `--write-batch` / `--only-write-batch`.
    pub batch: Option<BatchRecording>,
    /// Push itemize callback (client-as-sender itemized output).
    pub itemize: Option<&'i mut dyn ItemizeCallback>,
    /// Re-applies a daemon-advertised `MSG_IO_TIMEOUT` to the live socket.
    /// `Some` only on the daemon-pull (client receiver) path.
    /// upstream: io.c:1862 `read_a_msg()` case `MSG_IO_TIMEOUT`.
    pub io_timeout_reapply: Option<IoTimeoutReapply>,
    /// Per-entry daemon transfer-log hook. `Some` only when a daemon module has
    /// `transfer logging = yes`; drives the per-file `log_item(FLOG)` writes.
    pub daemon_log: Option<DaemonLog>,
    /// Caller-owned counter for the raw bytes read once `setup_protocol` is
    /// done, so the caller can name them when the transfer fails.
    /// upstream: io.c:1002 counts `stats.total_read` only through perform_io,
    /// which setup_protocol's reads bypass (io.c:2293-2296, main.c:1422).
    pub bytes_read: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// Marked when a pulling client crosses upstream's receiver/generator
    /// fork, so the caller can name the role that reports a failure.
    /// upstream: main.c:1141 `do_recv()`.
    pub fork_point: Option<Arc<ForkPoint>>,
    /// Renders the lines a daemon sender reports for a fatal failure with the
    /// given `RERR_*`. `Some` only on the daemon path, whose messages go to
    /// the client as `MSG_ERROR` frames ahead of its `MSG_ERROR_EXIT`.
    /// upstream: clientserver.c:1218 `msgs2stderr = 0`, log.c:1220-1246 log_exit()
    pub fatal_report: Option<&'p FatalReport<'p>>,
}

/// Renders a fatal failure and its `RERR_*` as newline-terminated lines.
pub type FatalReport<'a> = dyn Fn(&io::Error, i32) -> Vec<Vec<u8>> + Sync + 'a;

/// Ends the process with the given timeout, on a thread that is not the transfer's.
///
/// It is called when a read or write has passed `--timeout` and the system does not
/// let it be cancelled, so that the transfer cannot end by itself. It must not
/// return.
pub type GiveUp = Box<dyn FnOnce(io::Error) + Send>;

/// Runs a server transfer that may adopt a daemon-advertised `MSG_IO_TIMEOUT`.
///
/// Identical to [`run_server_with_handshake`] but takes an optional
/// `io_timeout_reapply` hook (via [`ServerTransferHooks`]). When the local side
/// is the client receiver of a daemon transfer
/// (`config.connection.client_mode && role == Receiver`) and a hook is supplied,
/// the demultiplexer adopts a daemon-advertised timeout and re-applies it to the
/// live socket, mirroring upstream `io.c:1862` (`read_a_msg()`). Every other caller passes
/// `None` through the thin wrapper above, so the default path is unchanged and
/// wire-identical.
#[cfg_attr(feature = "tracing", instrument(skip(stdin, stdout, hooks), fields(role = ?config.role, protocol = %handshake.protocol)))]
pub fn run_server_with_handshake_adopting<W: Write>(
    config: ServerConfig,
    handshake: HandshakeResult,
    stdin: &mut dyn Read,
    stdout: W,
    hooks: ServerTransferHooks<'_, '_>,
) -> ServerResult {
    run_server_over_transport(
        config,
        handshake,
        Box::new(fast_io::transport::BlockingStreams::new(stdin, stdout)),
        hooks,
    )
}

/// Runs a server transfer over `transport`, the connection every later byte
/// crosses.
///
/// The handshake has already happened; whatever its reader buffered past the
/// greeting travels in `handshake.buffered` and is served first. Protocol
/// setup reads exactly what it parses, then input buffering starts (upstream:
/// main.c:1422 start_server() -> setup_protocol(), io.c:1681
/// io_start_buffering_in()), and from there every read and write goes through
/// one transport core (upstream: io.c:1118 perform_io()).
///
/// # Errors
///
/// As [`run_server_with_handshake_adopting`].
#[cfg_attr(feature = "tracing", instrument(skip(transport, hooks), fields(role = ?config.role, protocol = %handshake.protocol)))]
pub fn run_server_over_transport<'a>(
    config: ServerConfig,
    mut handshake: HandshakeResult,
    transport: Box<dyn fast_io::transport::Transport + 'a>,
    hooks: ServerTransferHooks<'_, '_>,
) -> ServerResult {
    // The handshake reader may have buffered compat exchange bytes (TCP
    // coalescing in daemon mode); the core serves them before reading more,
    // since discarding them breaks protocol negotiation.
    let pending = std::mem::take(&mut handshake.buffered);
    let timeout = iobuf::IoTimeout::new(handshake.io_timeout, io_timeout_who(config.role));
    let core = iobuf::Core::new(transport, pending, timeout);
    run_server_on_core(config, handshake, core, hooks)
}

/// The server transfer from protocol setup on, over `core`.
fn run_server_on_core(
    mut config: ServerConfig,
    mut handshake: HandshakeResult,
    core: iobuf::SharedCore<'_>,
    hooks: ServerTransferHooks<'_, '_>,
) -> ServerResult {
    let ServerTransferHooks {
        progress,
        batch,
        itemize,
        io_timeout_reapply,
        daemon_log,
        bytes_read,
        fork_point,
        fatal_report,
    } = hooks;
    // upstream: options.c:3031-3041 - `--append` implies `--inplace`, applied by the
    // same parse_arguments() every peer runs. This is the one path shared by
    // the client's in-process half, the `--server` process and the daemon, so
    // the implication lands before setup_protocol()'s protocol < 29 checks.
    config.apply_append_implies_inplace();
    // FSM: begin at Handshake (version exchange is already complete when this
    // function is called - either via run_server_stdio or daemon greeting).
    let mut pipeline = TransferPipeline::new(config.role);

    // upstream: setup_protocol() skips binary exchange when remote_protocol != 0
    // (already set by @RSYNCD greeting or SSH handshake).
    let mut stdin = iobuf::CoreReader::new(&core);
    let mut stdout = iobuf::CoreWriter::new(&core);

    // upstream: main.c:1422 start_server() → setup_protocol(f_out, f_in)
    // Performs compat flags exchange + capability negotiation in RAW mode,
    // before multiplex activation.
    let is_server = !config.connection.client_mode;

    // upstream: daemon mode uses unidirectional negotiation (server sends,
    // client reads silently); SSH mode uses bidirectional exchange.
    let is_daemon_mode = config.connection.client_mode || handshake.client_args.is_some();

    // upstream: compat.c - do_compression is set by -z (short option) or by
    // --new-compress, --old-compress, --compress-choice=ALGO (long options).
    // upstream: options.c:3453 only puts 'z' in argstr for CPRES_ZLIB.
    // For zlibx, zstd, lz4, upstream sends long options instead.
    let (do_compression, compress_choice) = if config.connection.client_mode {
        // upstream: compat.c - client knows its own compress_choice from CLI args.
        // When --compress-choice is set, map it to its wire name; otherwise None.
        let choice = config.connection.compress_choice.map(|algo| algo.as_str());
        (config.flags.compress || choice.is_some(), choice)
    } else if let Some(args) = handshake.client_args.as_deref() {
        // Daemon-mode server: client args are the verbatim argv emitted by
        // upstream's server_options() before they were parsed into ServerConfig.
        // Scan them directly so the daemon path mirrors upstream's compat.c logic.

        let has_z = client_args_request_zlib(args);

        // upstream: options.c:3548-3553 - long options for non-ZLIB compression:
        //   CPRES_ZLIBX → --new-compress
        //   CPRES_ZLIB with explicit choice → --old-compress
        //   other (zstd/lz4) → --compress-choice=ALGO
        let choice: Option<&str> = args.iter().find_map(|arg| {
            let s = arg.as_str();
            if s == "--new-compress" {
                Some("zlibx")
            } else if s == "--old-compress" {
                Some("zlib")
            } else {
                s.strip_prefix("--compress-choice=")
                    .or_else(|| s.strip_prefix("--zc="))
            }
        });

        (has_z || choice.is_some(), choice)
    } else {
        // SSH server mode: handshake.client_args is None because the CLI
        // frontend has already parsed the argv into ServerConfig. Recover the
        // compression intent from the parsed flag string (`config.flags.compress`
        // for `-z`) and the explicit `--compress-choice` / `--new-compress` /
        // `--old-compress` long options preserved on `config.connection`.
        // upstream: options.c:3321 server_options() emits `-z` in the
        // compact arg string for CPRES_ZLIB, and the long-form variants for
        // other algorithms. Both flow through to ServerConfig here.
        let choice = config.connection.compress_choice.map(|algo| algo.as_str());
        (config.flags.compress || choice.is_some(), choice)
    };

    // upstream: options.c:2460-2462 - a `--compress-level` alone turns
    // compression on (CPRES_AUTO), with the codec left to negotiation.
    let do_compression = do_compression || config.connection.compression_level.is_some();
    // upstream: compat.c:553 - compression vstrings are only exchanged when
    // do_compression is active AND no explicit compress_choice was given.
    // When --compress-choice=ALGO is specified, both sides know the algorithm
    // and skip the vstring negotiation for compression.
    // upstream: compat.c:192 get_nni_by_name() - the lookup is case-insensitive.
    let compress_choice_algo = compress_choice
        .map(|name| protocol::CompressionAlgorithm::parse(&name.to_ascii_lowercase()))
        .transpose()
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid --compress-choice from client: {e}"),
            )
        })?;

    // upstream: compat.c:167-183 set_allow_inc_recurse() - the server grants
    // INC_RECURSE in either direction, gated only on the transfer options.
    let allow_inc_recurse = config.allows_inc_recurse();

    // In SSH server mode (client_args is None), pass the compact flag string
    // so setup_protocol can extract the `-e.xxx` capability string from it.
    // upstream: compat.c:170-171 - `client_info = shell_cmd` for SSH mode.
    let flag_str_ref = if handshake.client_args.is_none() && is_server {
        Some(config.flag_string.as_str())
    } else {
        None
    };

    // upstream: options.c:97,829 - do_compression_level is CLVL_NOT_SPECIFIED
    // unless the user passed --compress-level=N. The NSTR compress summary
    // renders it verbatim, so map an absent override to CLVL_NOT_SPECIFIED.
    let compression_level = config
        .connection
        .compression_level
        .map_or(protocol::nstr::CLVL_NOT_SPECIFIED, compression_level_to_i32);

    let setup_config = setup::ProtocolSetupConfig {
        protocol: handshake.protocol,
        skip_compat_exchange: handshake.compat_exchanged,
        client_args: handshake.client_args.as_deref(),
        flag_string: flag_str_ref,
        is_server,
        is_daemon_mode,
        do_compression,
        compress_choice: compress_choice_algo,
        compression_level,
        checksum_choice: config.checksum_choice,
        checksum_seed: config.checksum_seed,
        allow_inc_recurse,
        options_allow_inc_recurse: config.allows_inc_recurse(),
        // upstream: compat.c:787-789 - abort when --crtimes is requested but the
        // negotiated peer lacks CF_VARINT_FLIST_FLAGS (rsync < 3.2.0).
        preserve_crtimes: config.flags.crtimes,
        // upstream: compat.c:417-419 getenv_nstr() - the recording client sets
        // `write_batch`; a server is told only by `--only-write-batch=X`, which
        // a push forwards to its receiver (options.c:3586-3587).
        write_batch: batch.is_some() || config.flags.only_write_batch,
    };
    // upstream: compat.c:671-730 - every peer refuses options the negotiated
    // protocol cannot carry before any further exchange. `local_server` is
    // only set for a local copy, which oc runs through the engine instead.
    setup::refuse_unsupported_options(
        handshake.protocol,
        &setup::ProtocolRestrictionFlags {
            preserve_acls: config.flags.acls,
            preserve_xattrs: config.flags.xattrs,
            fuzzy_basis: config.flags.fuzzy_level > 0,
            basis_dirs: &config.reference_directories,
            inplace: config.write.inplace,
            prune_empty_dirs: config.flags.prune_empty_dirs,
            delay_symlinks: config.write.delay_symlinks,
            ..Default::default()
        },
    )?;
    let setup_result = setup::setup_protocol(&mut stdout, &mut stdin, &setup_config)?;

    // upstream: main.c client_run() - a client sets fd 2 blocking after
    // setup_protocol(), once ssh is done twiddling its descriptors. A server
    // leaves it alone: a remote shell may give it one open file for its output
    // and fd 2, and the output has to stay non-blocking. Like upstream's void
    // set_blocking(), a failure here is not an error.
    if config.connection.client_mode {
        let _ = fast_io::force_blocking_stderr();
    }

    // FSM: Handshake complete (setup_protocol exchanged compat flags, checksum
    // seed, and capability negotiation). Advance to FilterExchange.
    pipeline
        .advance_to(TransferPhase::FilterExchange)
        .map_err(fsm_error)?;

    handshake.negotiated_algorithms = setup_result.negotiated_algorithms;
    handshake.compat_flags = setup_result.compat_flags;
    handshake.checksum_seed = setup_result.checksum_seed;

    // upstream: compat.c:856 parse_compress_choice(1) -> token.c:55
    // init_compression_level(), which runs AFTER negotiate_the_strings()
    // (compat.c:845) and "might turn compression off". The meaning of
    // `--compress-level=0` depends on the codec's off_level, pinned or
    // negotiated, so it can only be resolved here. zlib/zlibx have
    // off_level 0, so a literal 0 sets do_compression = CPRES_NONE and the
    // sender frames plain tokens; zstd/lz4 have off_level CLVL_NOT_SPECIFIED and
    // map a literal 0 to their default level, so compression stays on. Only the
    // off case needs handling: every non-off level already reaches the encoder
    // correctly through the negotiated codec's own clamp. This runs identically
    // on both peers (each holds the negotiated codec and the forwarded
    // do_compression_level, options.c:3485), so the framing decision stays
    // symmetric.
    if do_compression
        && let Some(negotiated) = handshake.negotiated_algorithms.as_mut()
        && negotiated_level_disables_compression(compression_level, negotiated.compression)
    {
        negotiated.compression = protocol::CompressionAlgorithm::None;
        config.connection.compression_level = None;
    }

    // upstream: compat.c:814-815 - CF_INPLACE_PARTIAL_DIR sets inplace_partial
    // for every role. Only the receiver also requires a partial dir
    // (receiver.c:1294); the sender's updating_basis_file (sender.c:688) does
    // not, because a pull client never forwards --partial-dir (options.c:3622)
    // yet still writes its partial-dir resume in place.
    if let Some(flags) = setup_result.compat_flags
        && flags.contains(protocol::CompatibilityFlags::INPLACE_PARTIAL_DIR)
    {
        config.write.inplace_partial = true;
    }

    // upstream: compat.c:759,783 - CF_AVOID_XATTR_OPTIM only signals
    // "avoid the xattr hardlink optimization" (want_xattr_optim) and is
    // gated on protocol_version >= 31. Its absence does NOT mean the peer
    // lacks xattr support: proto-30 peers (rsync 3.0.x) never define the
    // flag yet fully preserve xattrs, and the 'x' capability that drives it
    // is emitted unconditionally (options.c:3799). A remote genuinely built
    // without SUPPORT_XATTRS rejects -X at option-parse time instead. So we
    // must NOT disable xattr preservation here - doing so half-disabled the
    // sender and desynced the proto-30 flist ("xa index out of range").

    // upstream: options.c:2292-2317 - when compiled without SUPPORT_ACLS or
    // SUPPORT_XATTRS, the server rejects -A/-X from the client.
    // Deviation from upstream: oc clears the feature-gated flags and warns
    // instead of failing, so the transfer proceeds without that metadata type.
    let cleared = config.flags.clear_unsupported_features();
    for feature in &cleared {
        let role_suffix = match config.role {
            ServerRole::Receiver => role_trailer::receiver(),
            ServerRole::Generator => role_trailer::generator(),
        };
        eprintln!(
            "WARNING: {feature} are not supported on this host - disabling preservation {}{}",
            role_trailer::error_location!(),
            role_suffix
        );
    }

    // Flush raw-mode data before wrapping in multiplexed writer.
    stdout.flush()?;

    // upstream: io.c:1118 perform_io() - every byte in or out crosses one core,
    // which owns the fixed 32KB iobuf.in (io.c:1695, never resized: io.c:702)
    // beneath the multiplex demuxer, so no decoder touches the descriptor
    // (io.c:320), and which counts raw transport reads below the demuxer and
    // token decompression, as upstream's `stats.total_read` (io.c:1002).
    let bytes_received_counter = bytes_read.unwrap_or_default();
    iobuf::Core::start_buffering(&core, std::sync::Arc::clone(&bytes_received_counter));
    // upstream: io.c perform_io() checks `stop_at_utime`; safe_read(), which
    // protocol setup uses, does not.
    iobuf::Core::stop_at(
        &core,
        config.stop_at.map(TransferDeadline::from_system_time),
    );
    let mut reader = reader::ServerReader::new_plain(stdin);

    // upstream: io.c:1862-1863 - only the client receiver adopts a
    // daemon-advertised MSG_IO_TIMEOUT (`am_server || am_generator` treat it as
    // an invalid message). The re-apply hook is supplied only on the daemon-pull
    // path, so its presence plus the client-receiver role gates adoption exactly
    // as upstream does. The client's own --timeout is the current value the
    // adoption test compares against (upstream io.c:1876 `!io_timeout || io_timeout > val`).
    if let Some(reapply) = io_timeout_reapply
        && config.connection.client_mode
        && config.role == crate::role::ServerRole::Receiver
    {
        let waits = iobuf::Core::shared_timeout(&core);
        let adopt = IoTimeoutReapply(Arc::new(move |secs: u32| {
            waits.store(u64::from(secs), std::sync::atomic::Ordering::Relaxed);
            reapply.apply(secs)
        }));
        reader.enable_io_timeout_adoption(handshake.io_timeout.map(|secs| secs as u32), adopt);
    }

    // upstream: io.c:1890 MSG_DELETED -> log.c:1197-1205 log_delete() - the client
    // (a push client is the sender/generator role) renders each MSG_DELETED the
    // remote receiver forwards, gating on its own info=del / itemize verbosity.
    // Capture the gate now, on the setup thread where the verbosity
    // thread-local is valid, so the read loop never depends on its own
    // thread's state. `-v` sets INFO_GTE(DEL, 1)
    // (options.c:282), so verbose_level covers the common case even if the
    // read loop runs elsewhere; --info=del without -v is caught by info_gte.
    if config.connection.client_mode && config.role == crate::role::ServerRole::Generator {
        reader.enable_deleted_render(reader::DeletedRender {
            itemize: config.flags.info_flags.itemize,
            show_plain: config.flags.verbose_level >= 1
                || logging::info_gte(logging::InfoFlag::Del, 1),
        });
    }

    // upstream: io.c:1047 - stats.total_written counts every byte the raw
    // descriptor accepts, multiplex frame headers included, in perform_io();
    // the sender samples it at its handle_stats point (main.c:356-357) and
    // reports it as "Total bytes sent".
    let bytes_sent_counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    iobuf::Core::start_output_accounting(
        &core,
        std::sync::Arc::clone(&bytes_sent_counter),
        bandwidth_limiter(&config, iobuf::Core::can_poll(&core)),
    );
    let unsent_output = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    if config.role == ServerRole::Receiver {
        iobuf::Core::keep_output(&core, Arc::clone(&unsent_output));
    }

    // upstream: log.c:626-635 rwrite() - a server frames each diagnostic for
    // its peer the moment it is produced. Installed before the writer exists
    // so the multiplex writer it becomes sends the queue in production order.
    let _peer_diagnostics = (!config.connection.client_mode).then(|| {
        writer::peer_sink::PeerDiagnostics::install(daemon_log.as_ref().map(|dl| dl.log.clone()))
    });

    // MultiplexWriter provides 64KB buffering (matching upstream iobuf_out).
    let mut writer = writer::ServerWriter::new_plain(stdout);

    let mplex_out = requires_multiplex_output(
        config.connection.client_mode,
        config.role,
        handshake.protocol,
        setup_result.compat_flags,
    );
    if mplex_out {
        writer = writer.activate_multiplex()?;
        // upstream: log.c:626 - a server routes its diagnostic lines by
        // msgs2stderr, resolved once the protocol is known (compat.c:661-662).
        if !config.connection.client_mode {
            writer.set_message_routing(
                writer::MessageRoute::resolve(config.connection.msgs2stderr, handshake.protocol),
                handshake.protocol,
            );
        }
        if let Some(mux) = writer.mux_out() {
            iobuf::Core::attach_mux(&core, mux);
        }
    }

    // upstream: io.c:set_io_timeout() derives allowed_lull = (io_timeout + 1) / 2
    // (io.c:1395). Once configured, the generator/sender loop emits an empty
    // MSG_DATA keepalive during an I/O lull so the peer's timeout does not fire.
    // Without --timeout there is no lull tracking and the wire stays identical.
    if let Some(timeout_secs) = handshake.io_timeout {
        // upstream: (io_timeout + 1) / 2, i.e. ceil(io_timeout / 2).
        let allowed_lull = std::time::Duration::from_secs(timeout_secs.div_ceil(2));
        writer.set_allowed_lull(Some(allowed_lull));
        // upstream: the sender's reads queue a keepalive while nothing has
        // been written (io.c:997-1000 with last_io_out still 0, io.c:116).
        // The receiving side's generator starts unwritten too, but its pokes
        // come from its per-entry checks and file-list waits
        // (receiver::loopchk), not from reads of the delta stream.
        if config.role == ServerRole::Generator {
            iobuf::Core::keepalive_on_read(&core);
        }
    }

    if config.connection.client_mode && config.role == ServerRole::Receiver {
        become_copy_as_client(&mut config)?;
    }
    if config.connection.client_mode {
        send_client_filter_list(
            &mut writer,
            &config.connection.filter_rules,
            config.role == ServerRole::Generator,
            config.deletion.delete_excluded,
            handshake.protocol,
            client_sends_filter_list(&config, handshake.protocol),
        )?;
    }
    // upstream: main.c:1548-1553 - after sending filter list, forward
    // pre-read --files-from data to the remote daemon's generator so it
    // can build the file list from the forwarded filenames.
    // This applies only in client-mode pull (Receiver), where the daemon's
    // generator reads filenames from the protocol stream.
    if config.connection.client_mode
        && config.role == ServerRole::Receiver
        && let Some(data) = config.connection.files_from_data.take()
    {
        // upstream: io.c:1494 start_filesfrom_forwarding - below protocol 31
        // the client-receiver forwards its files-from names un-multiplexed
        // (MPLX_TO_BUFFERED). At protocol 30 the client's output IS
        // multiplexed (need_messages_from_generator, main.c:1540-1541), so
        // without this bypass the names would be MSG_DATA-framed while a
        // real upstream sender reads them raw. At protocol >= 31 they stay
        // framed; below 30 the stream is already plain so both paths match.
        if handshake.protocol.forwards_files_from_unmultiplexed() && writer.is_multiplexed() {
            writer.write_raw(&data)?;
        } else {
            writer.write_all(&data)?;
            writer.flush()?;
        }
    }
    if config.connection.client_mode && config.role == ServerRole::Generator {
        become_copy_as_client(&mut config)?;
    }

    // upstream: main.c:1425-1430 - `if (am_daemon && io_timeout &&
    // protocol_version >= 31) send_msg_int(MSG_IO_TIMEOUT, io_timeout)`. The
    // gate is `am_daemon`, not "server": an SSH server process has an
    // `io_timeout` of its own once the client forwards `--timeout`, and it must
    // still not advertise one. `daemon_module` is set exactly when this process
    // is the daemon serving a module, so it is oc's `am_daemon`.
    if !config.connection.client_mode
        && config.connection.daemon_module.is_some()
        && let Some(timeout_secs) = handshake.io_timeout
        && handshake.protocol.supports_extended_goodbye()
    {
        use protocol::MessageCode;
        let timeout_bytes = (timeout_secs as i32).to_le_bytes();
        writer.send_message(MessageCode::IoTimeout, &timeout_bytes)?;
    }

    // upstream: io.c:start_write_batch() - activate batch recording after setup
    // but before file list data flows. The callback writes the batch header with
    // negotiated protocol values, then the recorder is attached at the multiplex layer.
    let mut chained_reader = reader;
    // upstream: main.c:399-409 - a client sender writes the batch stats trailer
    // straight to `batch_fd`, so keep a second handle on the batch file for the
    // generator role. `None` on a pull: there the whole trailer arrives over the
    // wire and the read tee already records it.
    let mut batch_stats_sink = None;
    if let Some(batch_recording) = batch {
        (batch_recording.on_setup_complete)(
            i32::from(handshake.protocol),
            setup_result.compat_flags,
            handshake.checksum_seed,
        )?;

        if batch_recording.is_sender {
            batch_stats_sink = Some(crate::generator::BatchStatsSink(
                batch_recording.recorder.clone(),
            ));
            writer.set_batch_recorder(batch_recording.recorder)?;
        } else {
            chained_reader.set_batch_recorder(batch_recording.recorder);
        }
    }

    // Input multiplex activation deferred to each role after reading filter list.

    // Captured before `config` is moved into the role context below; the client
    // receiver reports the sender's transmitted counters, not its own wire tally.
    let client_mode = config.connection.client_mode;

    // Captured before `handshake` is borrowed by the role context: the
    // `MSG_ERROR_EXIT` gate below needs it after the dispatch has ended.
    let negotiated_protocol = handshake.protocol.as_u8();
    let error_exit_reaches_peer =
        error_exit_reaches_peer(config.role, config.connection.is_daemon_connection);
    let over_daemon_socket = config.connection.is_daemon_connection;
    let death_log = daemon_log.as_ref().map(|dl| dl.log.clone());
    let role = config.role;
    // upstream: main.c:1141 - the receiving side forks once its file list is
    // in; where a failure struck decides who answers the peer's exit frame.
    let fork_point = fork_point.unwrap_or_default();
    if role == ServerRole::Receiver {
        iobuf::Core::name_timeout_after_fork(&core, Arc::clone(&fork_point));
    }

    let outcome: ServerResult = 'dispatch: {
        match config.role {
            ServerRole::Receiver => {
                // upstream: main.c:1308-1309 do_server_recv() - only a server
                // receiver prints this. Its argc still counts the chdir slot,
                // the `.` that do_cmd() always sends (main.c:652) and the
                // server argv parse has already consumed from `config.args`.
                if !client_mode {
                    logging::debug_log!(
                        Recv,
                        1,
                        "server_recv({}) starting pid={}",
                        config.args.len() + 1,
                        std::process::id()
                    );
                }
                let mut ctx = ReceiverContext::new(&handshake, config, pipeline);
                // upstream: receiver.c:870 - a daemon receiver's `itemizing` is
                // `logfile_format_has_i`, and every processed entry reaches
                // `maybe_log_item()`/`log_item(FLOG)` for the module log file. Arm
                // the per-entry FLOG collection before the transfer runs.
                if let Some(dl) = daemon_log.as_ref() {
                    ctx.set_daemon_log_sink(dl.log.clone());
                    if dl.transfer_logging {
                        ctx.enable_daemon_log(dl.format_has_i);
                    }
                }
                // upstream: flist.c:3233/3437 - recv_file_list() measures its span
                // against the raw read counter to accumulate stats.flist_size.
                ctx.set_raw_read_counter(std::sync::Arc::clone(&bytes_received_counter));
                ctx.set_unsent_output(unsent_output);
                ctx.set_fork_point(Arc::clone(&fork_point));
                // upstream: io.c:1047 - stats.total_written tracking
                let mut counting_writer = writer::CountingWriter::new(&mut writer);
                let mut stats = match ctx.run(&mut chained_reader, &mut counting_writer, progress) {
                    Ok(stats) => stats,
                    Err(error) => break 'dispatch Err(error),
                };
                stats.flist_size = ctx.flist_size();
                stats.bytes_sent = counting_writer.bytes_written();
                // upstream: io.c:1002 - stats.total_read counts raw bytes read off the
                // socket (mux frames + compressed tokens), below decompression. Source
                // bytes_received from the wire counter so --stats reports compressed
                // wire bytes, not the post-decompression literal byte total.
                stats.bytes_received =
                    bytes_received_counter.load(std::sync::atomic::Ordering::Relaxed);

                // upstream: main.c:351-411 handle_stats() - the sender is the only
                // process with the authoritative byte totals. A client receiver reads
                // the sender's cached raw counters over the wire (main.c:390-398) and
                // swaps their meaning: it prints the sender's total_read as "Total
                // bytes sent" and the sender's total_written as "Total bytes received".
                // Its own wire tally diverges by the trailing stats/goodbye bytes the
                // sender wrote after sampling, so prefer the transmitted figures.
                // Absent (empty file list, no stats trailer) keeps the local tally,
                // matching upstream's `if (f < 0 && !am_sender)` no-op (main.c:388).
                if client_mode && let Some(sender_stats) = ctx.sender_stats() {
                    stats.bytes_sent = sender_stats.total_read;
                    stats.bytes_received = sender_stats.total_written;
                    // upstream: main.c:395-398 - the flist times are adopted too.
                    stats.flist_buildtime_ms = sender_stats.flist_buildtime_ms.unwrap_or(0);
                    stats.flist_xfertime_ms = sender_stats.flist_xfertime_ms.unwrap_or(0);
                }

                // A custom `--out-format` on a pull buffered its per-file rows as
                // metadata events (the receiver suppressed its own stdout). Hand each
                // one to the client callback in flist-index order so the CLI renders
                // the user's template - mirroring how the push sender feeds the same
                // callback. No-op unless the client set `out_format_active`.
                if let Some(cb) = itemize {
                    for row in ctx.drain_event_rows() {
                        cb.on_itemize_row(&row.as_row());
                    }
                }

                Ok(ServerStats::Receiver(stats))
            }
            ServerRole::Generator => {
                let mut paths = Vec::with_capacity(config.args.len());
                paths.extend(config.args.iter().map(std::path::PathBuf::from));

                let mut ctx = GeneratorContext::new(&handshake, config, pipeline);
                ctx.batch_stats_sink = batch_stats_sink;
                // upstream: sender.c:555/644 - a daemon sender's `itemizing` is
                // `logfile_format_has_i`, and every processed entry reaches
                // `maybe_log_item()`/`log_item(FLOG)` for the module log file.
                if let Some(dl) = daemon_log.as_ref() {
                    ctx.set_daemon_log_sink(dl.log.clone());
                    if dl.transfer_logging {
                        ctx.enable_daemon_log(dl.format_has_i);
                    }
                }
                // upstream: io.c:1002/1047 - the sender's handle_stats() reports the raw
                // descriptor counters. Hand the generator the transport-level wire
                // counters so it samples total_written/total_read at its handle_stats
                // point (main.c:356-357), below multiplex framing, matching upstream.
                ctx.set_wire_counters(
                    std::sync::Arc::clone(&bytes_sent_counter),
                    std::sync::Arc::clone(&bytes_received_counter),
                );
                // upstream: io.c:104-113 - one `iobuf` owns both directions. The
                // output comes back after the role ends, for the error report
                // `announce_error_exit` sends on it.
                let mut io = iobuf::IoBuf::new(chained_reader, writer.take());
                let result = ctx.run(&mut io, &paths, progress, itemize);
                (chained_reader, writer) = io.into_parts();
                let stats = match result {
                    Ok(stats) => stats,
                    Err(error) => break 'dispatch Err(error),
                };

                // upstream: the daemon sender's per-file `log_item(FLOG)` writes
                // (sender.c:644 maybe_log_item / sender.c:884 log_item).
                if let Some(dl) = daemon_log {
                    for (_idx, rows) in ctx.drain_daemon_log_rows() {
                        for row in rows {
                            dl.log.write_row(&row);
                        }
                    }
                }

                Ok(ServerStats::Generator(stats))
            }
        }
    };

    // upstream: main.c do_server_sender(), do_server_recv() - io_flush(FULL_FLUSH)
    // ends each role.
    let outcome = outcome.and_then(|stats| match iobuf::Core::finish_output(&core) {
        Err(error) if !is_early_close_error(&error) => Err(error),
        _ => Ok(stats),
    });
    let outcome = outcome.map_err(|error| iobuf::Core::name_stop(&core, error));

    match outcome {
        Ok(stats) => Ok(stats),
        Err(error) => {
            iobuf::Core::begin_exit(&core);
            // upstream: generator.c:2091-2093 - the parent-dir abort exits from
            // the generator process, so cleanup.c:267 sees `am_receiver` clear.
            let exit_reader = match role {
                ServerRole::Generator => error_exit::ExitReader::Sender,
                ServerRole::Receiver => error_exit::ExitReader::for_receiver(
                    &error,
                    fork_point.total_read_at_fork().is_some(),
                ),
            };
            let exit_code = match remote_exit_code(&error) {
                // upstream: io.c:2031-2069 - the peer's code is answered, then
                // _exit_cleanup(val) runs with it.
                Some(received) => {
                    let received = (received != 0).then_some(received);
                    if let Some(echo) =
                        error_exit::echo_for(exit_reader, received, negotiated_protocol)
                    {
                        let _ = error_exit::send_echo(&mut writer, echo);
                    }
                    chained_reader.take_error_exit();
                    received.unwrap_or(0)
                }
                None => {
                    queue_fatal_report(
                        &mut writer,
                        &error,
                        negotiated_protocol,
                        error_exit_reaches_peer,
                        fatal_report,
                    );
                    announce_error_exit(
                        &mut writer,
                        &error,
                        negotiated_protocol,
                        error_exit_reaches_peer,
                    );
                    // upstream: cleanup.c:277-278 - a receiving side that sends
                    // no MSG_ERROR_EXIT still flushes the messages it queued.
                    let exit_code = error_exit::local_exit_code(&error);
                    if error_exit::flushes_queued_messages(exit_code, exit_reader) {
                        let _ = writer.flush_all_pending();
                    }
                    exit_code
                }
            };
            let mut timed_out = error.kind() == io::ErrorKind::TimedOut;
            if error_exit::waits_for_peer(
                exit_code,
                negotiated_protocol,
                exit_reader,
                over_daemon_socket,
            ) {
                // upstream: io.c:1158-1160 - with no `--timeout` the wait is
                // bounded at 60 seconds.
                iobuf::Core::arm_timeout_if_unset(&core, DEATH_WAIT_SECS);
                if let Some(failure) = error_exit::drain_until_peer_exits(
                    &mut chained_reader,
                    &mut writer,
                    exit_reader,
                    negotiated_protocol,
                ) {
                    timed_out |= matches!(failure, error_exit::ExitWaitFailure::Timeout(_));
                    // upstream: log.c:586-598 - a daemon logit()s the line; a
                    // client's FERROR goes to stderr (log.c:626-635), after
                    // the trailer its caller prints (cleanup.c:242-274).
                    match &death_log {
                        Some(log) => log.write(failure.log_line().as_bytes()),
                        None if client_mode => {
                            return Err(error_exit::after_exit_wait(error, failure));
                        }
                        None => {}
                    }
                }
            }
            // What the report above could not write at once. A peer that has
            // proved silent gets no second wait.
            if !timed_out {
                iobuf::Core::arm_timeout_if_unset(&core, DEATH_WAIT_SECS);
                let _ = iobuf::Core::finish_output(&core);
            }
            Err(error)
        }
    }
}

/// The bound noop_io_until_death() puts on its wait when no `--timeout` is set
/// (upstream: io.c:1159-1160 `set_io_timeout(60)`).
const DEATH_WAIT_SECS: u64 = 60;

/// Tells the peer which `RERR_*` this side is exiting with, so it exits with the
/// same code instead of inferring one from the connection dropping.
///
/// This is upstream's `_exit_cleanup()` tail, ported arm for arm:
///
/// ```c
/// if (exit_code && exit_code != RERR_SOCKETIO && exit_code != RERR_STREAMIO
///  && exit_code != RERR_SIGNAL1 && exit_code != RERR_TIMEOUT && !shutting_down) {
///         if (protocol_version >= 31 || am_receiver) {
///                 if (line > 0)
///                         send_msg_int(MSG_ERROR_EXIT, exit_code);
///                 ...
/// ```
///
/// The four excluded codes are the ones whose own failure mode is the transport,
/// so writing another frame down it is pointless. `line > 0` is upstream's guard
/// against echoing an exit that a *received* `MSG_ERROR_EXIT` caused
/// (io.c:2069 re-enters `_exit_cleanup` with a negative line); oc's equivalent
/// is a [`RemoteExitError`] anywhere in the failure's source chain.
///
/// Upstream's gate reads `protocol_version >= 31 || am_receiver`, but only the
/// first half is a *wire* condition. `am_receiver` is true in the forked
/// receiver child, whose `send_msg()` buffers into the sibling message channel
/// its parent generator drains - not into the socket the client reads. oc runs
/// one process with no sibling channel, so porting `am_receiver` as a wire
/// exemption would emit the frame where upstream emits nothing. Measured against
/// rsync 3.5.0 over a remote shell, a server-receiver failure that reports 3 to
/// the client at protocol 32 reports 12 at `--protocol=30`, which is the gate
/// this port has to reproduce: protocol 31 and up, both roles.
///
/// A non-multiplexed writer has no frame to carry the code; `send_error_exit`
/// reports that as an error which is deliberately dropped, exactly as upstream's
/// `io_flush()` is a no-op with no multiplexed output active.
///
/// # Upstream Reference
///
/// - `cleanup.c:263-279` - the gate and `send_msg_int(MSG_ERROR_EXIT, exit_code)`.
/// - `errcode.h` - `RERR_SOCKETIO`/`RERR_STREAMIO`/`RERR_SIGNAL1`/`RERR_TIMEOUT`.
///
/// `reaches_peer` is [`error_exit_reaches_peer`]: a frame upstream would queue
/// but never flush is not written at all. The flush also carries the fatal
/// report [`queue_fatal_report`] queued ahead of the frame.
/// Returns the `RERR_*` code when [`announce_error_exit`] will send
/// `MSG_ERROR_EXIT`, or `None` when nothing reaches the peer.
fn announced_exit_code(error: &io::Error, protocol_version: u8, reaches_peer: bool) -> Option<i32> {
    if !reaches_peer || remote_exit_code(error).is_some() || protocol_version < 31 {
        return None;
    }
    let exit_code = crate::error::rerr_for_io_error(error);
    // upstream: cleanup.c:263-264 - a transport-class failure is not announced over
    // that same transport.
    const RERR_SOCKETIO: i32 = 10;
    const RERR_STREAMIO: i32 = 12;
    const RERR_SIGNAL1: i32 = 19;
    const RERR_TIMEOUT: i32 = 30;
    if exit_code == 0
        || matches!(
            exit_code,
            RERR_SOCKETIO | RERR_STREAMIO | RERR_SIGNAL1 | RERR_TIMEOUT
        )
    {
        return None;
    }
    Some(exit_code)
}

fn announce_error_exit<W: Write>(
    writer: &mut writer::ServerWriter<W>,
    error: &io::Error,
    protocol_version: u8,
    reaches_peer: bool,
) {
    if let Some(exit_code) = announced_exit_code(error, protocol_version, reaches_peer)
        && writer.send_error_exit(exit_code).is_ok()
    {
        let _ = writer.flush_all_pending();
    }
}

/// Emits a fatal failure's cause and log_exit() trailer through `rwrite()`
/// routing before `MSG_ERROR_EXIT` is sent when this server frames its error
/// lines or is about to announce the exit to the peer.
///
/// When `msgs2stderr` is clear, lines queue in `iobuf.msg`. They leave with
/// [`announce_error_exit`], or below protocol 31 with the flush a receiving side
/// runs on its way out ([`error_exit::flushes_queued_messages`]); after a
/// transport-class failure they reach neither the wire nor stderr. When
/// `msgs2stderr` is set and `MSG_ERROR_EXIT` will be sent, `send_diagnostic`
/// writes straight to stderr now so a client
/// that signals the remote shell on the frame cannot truncate it; unannounced
/// stderr exits (such as a forked receiver's `RERR_STREAMIO`) stay with the
/// caller so the generator's EOF line stands alone.
///
/// upstream: log.c:626-636 rwrite(); compat.c:661-662 and clientserver.c:1218
/// clear `msgs2stderr`; cleanup.c:242-247 prints nothing for an exit the peer
/// asked for; log.c:1220-1246 before cleanup.c:271 send_msg_int(MSG_ERROR_EXIT).
fn queue_fatal_report<W: Write>(
    writer: &mut writer::ServerWriter<W>,
    error: &io::Error,
    protocol_version: u8,
    reaches_peer: bool,
    report: Option<&FatalReport<'_>>,
) {
    let Some(report) = report else {
        return;
    };
    if remote_exit_code(error).is_some()
        || (!writer.frames_errors()
            && announced_exit_code(error, protocol_version, reaches_peer).is_none())
    {
        return;
    }
    for line in report(error, crate::error::rerr_for_io_error(error)) {
        let _ = writer.send_diagnostic(protocol::MessageCode::Error, &line);
    }
}

/// Whether a `MSG_ERROR_EXIT` this side queues ever reaches the peer.
///
/// A receiver flushes the frame at once. A sender never flushes it itself
/// (`if (!am_sender) io_flush(MSG_FLUSH)`): the frame leaves only through the
/// `perform_io()` drain inside `noop_io_until_death()`'s read loop, and that
/// loop returns at once when messages go to stderr outside a socket daemon
/// (`msgs2stderr && daemon_connection >= 0`). So a sender over a remote shell
/// exits with the frame unsent and its peer sees the connection close, while a
/// daemon sender's frame is delivered.
///
/// Measured against rsync 3.5.1 with strace: a remote-shell server sender that
/// fails in the file list, in an incremental sub-list, or in the delta loop
/// writes no frame before `exit_group`, and the client exits 12 or 10 from the
/// broken stream; a daemon server sender's frame arrives and the client exits
/// with its code. A daemon reached over a remote shell is not told apart here.
///
/// upstream: cleanup.c:265-274 _exit_cleanup(), io.c:1145-1154
/// noop_io_until_death(), options.c:108 msgs2stderr, clientserver.c:1218
const fn error_exit_reaches_peer(role: ServerRole, over_daemon_socket: bool) -> bool {
    !matches!(role, ServerRole::Generator) || over_daemon_socket
}

/// Walks the source chain of an `io::Error` looking for a [`RemoteExitError`],
/// which marks a failure that a peer's own `MSG_ERROR_EXIT` produced.
///
/// upstream: io.c:2069 - the handler re-enters `_exit_cleanup` with a negative
/// line so the same code is not sent straight back out.
///
/// The client side reads the same chain to exit with the peer's code rather than
/// with whatever local `ErrorKind` the aborted read produced.
#[must_use]
pub fn remote_exit_code(error: &io::Error) -> Option<i32> {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error.get_ref()?);
    while let Some(err) = source {
        if let Some(remote) = err.downcast_ref::<RemoteExitError>() {
            return Some(remote.code);
        }
        source = err.source();
    }
    None
}
