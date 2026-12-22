//! Wire protocol implementation for rsync protocol versions 28-33.
//!
//! This crate implements the negotiation and multiplexing primitives for the
//! rsync wire protocol. It mirrors upstream rsync 3.5.1 behaviour so that
//! higher layers can negotiate protocol versions, interpret legacy daemon
//! banners, exchange multiplexed `MSG_*` frames, encode file lists, and
//! perform delta transfers without depending on the original C sources.
//!
//! ## Protocol Version Support
//!
//! Supported protocol versions: **28 through 33** (inclusive), the versions
//! spoken by upstream rsync 2.6.0 through 3.5.1. Protocol 33 (upstream 3.5.1)
//! adds only `MSG_BLOCK_STATS`. The negotiated version is represented
//! by [`ProtocolVersion`], and [`SUPPORTED_PROTOCOLS`] lists all supported
//! numbers in descending order. [`select_highest_mutual`] derives the
//! highest version both peers advertise.
//!
//! ## Key Modules
//!
//! - [`flist`] - File list encoding and decoding (file entries, attributes).
//! - [`codec`] - Protocol version-aware wire encoding (Strategy pattern).
//!   Includes [`codec::ProtocolCodec`] for general encoding and
//!   [`codec::NdxCodec`] for file-list index encoding.
//! - [`wire`] - Wire protocol serialization for signatures, deltas, and file
//!   entries.
//! - `multiplex` / `envelope` - `MSG_*` control/data framing used once a
//!   session is negotiated. [`MplexReader`] and [`MplexWriter`] handle the
//!   24-bit-payload multiplexed channel.
//! - `varint` - Variable-length integer codec matching upstream rsync's
//!   `varint`/`varlong` encoding.
//! - `negotiation` - Incremental sniffers that classify handshake style
//!   (binary vs. legacy ASCII) without losing buffered bytes.
//! - [`acl`] - ACL wire protocol encoding and decoding.
//! - [`xattr`] - Extended attribute wire protocol encoding and decoding.
//! - `compatibility` - Post-negotiation compatibility flags shared by peers.
//! - [`filters`] - Filter list wire protocol encoding and decoding.
//! - [`stats`] - Transfer and delete statistics wire format.
//! - [`state`] - Type-safe state machine for rsync protocol phases.
//!
//! ## Golden Byte Tests
//!
//! `tests/golden_handshakes.rs` contains golden byte tests that pin the exact
//! wire bytes for handshake sequences across all supported protocol versions.
//! Any change to wire format must update the golden fixtures and justify the
//! deviation from upstream rsync behaviour.
//!
//! ## Invariants
//!
//! - [`SUPPORTED_PROTOCOLS`] always lists protocol numbers in descending order
//!   (32 through 28).
//! - Legacy negotiation helpers never drop or duplicate bytes: sniffed
//!   prefixes can be replayed verbatim into the parsing routines.
//! - Multiplexed message headers clamp payload lengths to the 24-bit limit
//!   used by upstream rsync.
//!
//! ## Examples
//!
//! Detect negotiation style from a buffered prologue:
//!
//! ```rust
//! use protocol::{detect_negotiation_prologue, NegotiationPrologue};
//!
//! assert_eq!(
//!     detect_negotiation_prologue(b"@RSYNCD: 30.0\n"),
//!     NegotiationPrologue::LegacyAscii
//! );
//! assert_eq!(
//!     detect_negotiation_prologue(&[0x00, 0x20, 0x00, 0x00]),
//!     NegotiationPrologue::Binary
//! );
//! ```
//!
//! Derive the highest mutually supported protocol version:
//!
//! ```rust
//! use protocol::{select_highest_mutual, ProtocolVersion};
//!
//! let negotiated = select_highest_mutual([33, 32]).expect("mutual version exists");
//! assert_eq!(negotiated, ProtocolVersion::NEWEST);
//! ```
#![deny(unsafe_code)]
#![deny(rustdoc::broken_intra_doc_links)]
#![deny(missing_docs)]
#![cfg_attr(not(test), warn(clippy::unwrap_used))]
#![cfg_attr(docsrs, feature(doc_cfg))]

/// ACL (Access Control List) wire protocol encoding and decoding.
pub mod acl;
mod am_root;
/// `--debug=BIND` producer emissions for daemon listener setup.
///
/// Hosts the trace helpers that mirror upstream rsync 3.5.1's
/// `DEBUG_GTE(BIND, 1)` diagnostics emitted from `socket.c::open_socket_in`
/// while iterating per-address-family during daemon listener setup.
pub mod bind;
/// `--debug=CHDIR` producer emissions for current-directory changes.
///
/// Hosts the trace helper that mirrors upstream rsync 3.5.1's single
/// `DEBUG_GTE(CHDIR, 1)` emission from `util1.c::change_dir`. Wires from
/// every successful `chdir()` syscall (notably the daemon chroot setup
/// in `crates/daemon/src/daemon/sections/privilege.rs::apply_chroot`).
pub mod chdir;
/// `--debug=CMD` producer emissions for remote command construction.
///
/// Hosts the trace helpers that mirror upstream rsync 3.5.1's
/// `DEBUG_GTE(CMD, N)` diagnostics emitted from `pipe.c`,
/// `clientserver.c`, `rsync.c`, and `main.c` during remote command
/// construction, secluded-args transmission, and daemon argument
/// forwarding.
pub mod cmd;
/// Protocol version-aware encoding/decoding using the Strategy pattern.
///
/// This module includes both [`codec::ProtocolCodec`] for general wire encoding and
/// [`codec::NdxCodec`] for file-list index encoding. See [`codec`] for details.
pub mod codec;
mod compatibility;
/// Debug I/O tracing for protocol wire operations.
pub mod debug_io;
/// Debug tracing system for protocol analysis.
pub mod debug_trace;
mod envelope;
mod error;
/// Error recovery and partial transfer handling for rsync protocol operations.
pub mod error_recovery;
/// Wire protocol for `--files-from` file list forwarding between client and server.
pub mod files_from;
/// Filter list wire protocol encoding and decoding.
pub mod filters;
/// File list encoding and decoding.
pub mod flist;
/// Basis file comparison type constants for alternate basis selection.
pub mod fnamecmp;
/// Filename encoding conversion (iconv) for cross-platform transfers.
pub mod iconv;
/// UID/GID mapping lists for name-based ownership transfer.
pub mod idlist;
/// `io_error` bit definitions and the peer-value sanitising mask.
pub mod io_error;
pub mod iobuf;
mod legacy;
/// Process-global `--max-alloc` allocation ceiling shared by wire decoders.
pub mod max_alloc;
mod multiplex;
mod negotiation;
/// `--debug=NSTR` producer emissions for algorithm-negotiation strings.
pub mod nstr;
/// Marker error type for genuine protocol violations (RERR_PROTOCOL).
pub mod protocol_violation;
/// Secluded-args (protect-args) stdin argument transmission protocol.
///
/// When `--protect-args` is active, arguments are sent over stdin as
/// null-separated strings instead of appearing on the remote command line.
pub mod secluded_args;
/// Type-safe state machine for rsync protocol phases.
pub mod state;
/// Transfer statistics wire format encoding and decoding.
pub mod stats;
/// Marker error type for option-usage refusals (RERR_SYNTAX).
pub mod syntax_violation;
mod varint;
mod version;
/// Wire protocol serialization for signatures, deltas, and file entries.
pub mod wire;
/// Extended attribute wire protocol encoding and decoding.
pub mod xattr;

pub use am_root::AmRoot;
pub use compatibility::{
    CompatibilityFlags, KnownCompatibilityFlag, KnownCompatibilityFlagsIter,
    ParseKnownCompatibilityFlagError, effective_s2length,
};
pub use envelope::{
    EnvelopeError, HEADER_LEN as MESSAGE_HEADER_LEN, LogCode, LogCodeConversionError,
    MAX_PAYLOAD_LENGTH, MPLEX_BASE, MessageCode, MessageHeader, ParseLogCodeError,
    ParseMessageCodeError,
};
pub use error::NegotiationError;
pub use files_from::{
    FILES_FROM_RECV_DEFAULT_DEADLINE, forward_files_from, read_files_from_stream,
    read_files_from_stream_with_deadline,
};
pub use fnamecmp::{FnameCmpType, InvalidFnameCmpType};
pub use iconv::{
    ConversionError, EncodingConverter, EncodingError, EncodingPair, FilenameConverter,
    converter_from_locale,
};
pub use io_error::{
    IOERR_DEL_LIMIT, IOERR_GENERAL, IOERR_VALID_MASK, IOERR_VANISHED, combine_flist_io_error,
    sanitize_peer_io_error,
};
pub use legacy::{
    AdvertisedDigests, DAEMON_AUTH_DIGEST_NAMES, DigestListTokens, EARLY_INPUT_CMD,
    EARLY_INPUT_MAX_SIZE, LEGACY_DAEMON_PREFIX, LEGACY_DAEMON_PREFIX_BYTES,
    LEGACY_DAEMON_PREFIX_LEN, LegacyDaemonGreeting, LegacyDaemonGreetingOwned, LegacyDaemonMessage,
    MissingGreetingToken, advertised_digests_in_greeting, daemon_auth_digest_list,
    format_daemon_auth_response, format_daemon_module_listing, format_legacy_daemon_greeting,
    format_legacy_daemon_message, is_version_banner, missing_greeting_token,
    parse_daemon_auth_response, parse_daemon_module_listing, parse_legacy_daemon_greeting,
    parse_legacy_daemon_greeting_bytes, parse_legacy_daemon_greeting_bytes_details,
    parse_legacy_daemon_greeting_bytes_owned, parse_legacy_daemon_greeting_details,
    parse_legacy_daemon_greeting_owned, parse_legacy_daemon_message,
    parse_legacy_daemon_message_bytes, parse_legacy_error_message,
    parse_legacy_error_message_bytes, parse_legacy_warning_message,
    parse_legacy_warning_message_bytes, write_daemon_auth_digest_list,
    write_legacy_daemon_greeting, write_legacy_daemon_message,
};
pub use max_alloc::{
    DEFAULT_MAX_ALLOC, MallocFailure, effective_max_alloc, malloc_failure, set_max_alloc,
};
#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
pub use multiplex::MultiplexCodec;
#[cfg(feature = "tokio-transfer")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio-transfer")))]
pub use multiplex::recv_msg_into_async;
pub use multiplex::{
    BorrowedMessageFrame, BorrowedMessageFrames, FrameReader, MessageFrame, MplexReader,
    MplexWriter, recv_msg, recv_msg_into, send_frame, send_keepalive, send_msg, send_msgs_vectored,
};
pub use negotiation::{
    BufferedPrefixTooSmall, ChecksumAlgorithm, ChoiceRefused, CompressionAlgorithm,
    NegotiationConfig, NegotiationPrologue, NegotiationPrologueDetector,
    NegotiationPrologueSniffer, NegotiationResult, ParseNegotiationPrologueError,
    ParseNegotiationPrologueErrorKind, choice_refused_error, detect_negotiation_prologue,
    negotiate_capabilities, negotiate_capabilities_with_override,
    read_and_parse_legacy_daemon_greeting, read_and_parse_legacy_daemon_greeting_details,
    read_legacy_daemon_line,
};
pub use protocol_violation::{
    ProtocolViolation, bare_protocol_exit, generator_protocol_violation, protocol_violation,
};
pub use stats::{CreatedStats, DeleteStats, TransferStats};
pub use syntax_violation::{SyntaxViolation, syntax_violation};
pub use varint::VarintOverflow;
pub use varint::{
    decode_varint, encode_varint_to_vec, read_int, read_longint, read_varint, read_varint_bounded,
    read_varint_size, read_varint30_int, read_varlong, read_varlong30, write_int, write_longint,
    write_varint, write_varint30_int, write_varlong, write_varlong30, write_vstring,
};
#[cfg(feature = "tokio-transfer")]
pub use varint::{read_int_async, read_longint_async, read_varint_async, read_varlong_async};
pub use version::{
    PROTOCOL_VERSION, ParseProtocolVersionError, ParseProtocolVersionErrorKind,
    ProtocolCapabilities, ProtocolVersion, ProtocolVersionAdvertisement, SUBPROTOCOL_VERSION,
    SUPPORTED_PROTOCOL_BITMAP, SUPPORTED_PROTOCOL_BOUNDS, SUPPORTED_PROTOCOL_COUNT,
    SUPPORTED_PROTOCOL_RANGE, SUPPORTED_PROTOCOLS, SUPPORTED_PROTOCOLS_DISPLAY,
    SupportedProtocolNumbersIter, SupportedVersionsIter, check_sub_protocol,
    get_subprotocol_version, select_highest_mutual,
};
