//! Logging and verbosity flag system for info and debug output control.
//!
//! This crate provides a thread-local verbosity configuration system that controls
//! which diagnostic messages are emitted. It mirrors upstream rsync's two-tier
//! flag system - info flags for user-visible output and debug flags for developer
//! diagnostics - as defined in `options.c:set_output_verbosity()`.
//!
//! # Architecture
//!
//! Upstream rsync uses two parallel arrays of per-category verbosity levels:
//! `info_verbosity[]` and `debug_verbosity[]` (upstream: options.c:245-260).
//! The `-v` flag increments a global verbose counter, and
//! `set_output_verbosity()` (upstream: options.c:533) walks both tables
//! cumulatively from level 0 through the requested level, setting individual
//! flags. Fine-grained overrides are available via `--info=FLAGS` and
//! `--debug=FLAGS` (upstream: options.c:parse_output_words()).
//!
//! This crate replicates that design:
//!
//! - [`VerbosityConfig`] holds [`InfoLevels`] and [`DebugLevels`], one `u8` per
//!   flag category.
//! - [`VerbosityConfig::from_verbose_level`] applies the same cumulative mapping
//!   as upstream's `set_output_verbosity()`.
//! - [`init`] installs the config into thread-local storage so that the
//!   [`info_log!`] and [`debug_log!`] macros can check levels without passing
//!   state.
//! - Events are collected into a thread-local buffer and drained via
//!   [`drain_events`] for the caller to route to stderr, the multiplex stream,
//!   or log files - mirroring upstream's `rwrite()` dispatch
//!   (upstream: log.c:rwrite()).
//!
//! # Verbosity-to-flag mapping
//!
//! | `-v` level | Info flags enabled | Debug flags enabled |
//! |------------|-------------------|-------------------|
//! | 0 | `NONREG` | (none) |
//! | 1 (`-v`) | `COPY,DEL,FLIST,MISC,NAME,STATS,SYMSAFE` | (none) |
//! | 2 (`-vv`) | `BACKUP,MISC2,MOUNT,NAME2,REMOVE,SKIP` | `BIND,CMD,CONNECT,DEL,DELTASUM,DUP,FILTER,FLIST,ICONV` |
//! | 3 (`-vvv`) | (same as 2) | `ACL,BACKUP,CONNECT2,DELTASUM2,DEL2,EXIT,FILTER2,FLIST2,FUZZY,GENR,OWN,RECV,SEND,TIME` |
//! | 4 (`-vvvv`) | (same as 2) | `CMD2,DELTASUM3,DEL3,EXIT2,FLIST3,ICONV2,OWN2,PROTO,TIME2` |
//! | 5+ | (same as 2) | `CHDIR,DELTASUM4,FLIST4,FUZZY2,HASH,HLINK` |
//!
//! # Error formatting
//!
//! The [`rsync_error_fmt!`] and [`rsync_warning_fmt!`] macros produce strings
//! matching upstream's diagnostic format (upstream: log.c:log_exit(),
//! errcode.h):
//!
//! ```text
//! rsync error: <text> (code N) at <basename>(<line>) [<role>=<version>]
//! ```
//!
//! # Usage
//!
//! ```rust,ignore
//! use logging::{VerbosityConfig, info_log, debug_log};
//!
//! // Initialize at session start
//! logging::init(VerbosityConfig::from_verbose_level(2));
//!
//! // Use logging macros anywhere
//! info_log!(Name, 1, "updated: {}", path);
//! debug_log!(Deltasum, 2, "block {} matched", block_num);
//! ```
//!
//! # Optional features
//!
//! - **`serde`** - Adds `Serialize`/`Deserialize` to all config types.
//! - **`tracing`** - Bridges the `tracing` crate to rsync's verbosity system
//!   via `RsyncLayer`, mapping tracing targets like `rsync::copy` to the
//!   corresponding info/debug flags.

#![deny(missing_docs)]
#![deny(unsafe_code)]
#![deny(rustdoc::broken_intra_doc_links)]
#![cfg_attr(not(test), warn(clippy::unwrap_used))]

mod change_dir;
mod config;
mod context;
#[cfg(any(windows, test))]
mod cygwin_errno;
mod errno_text;
/// Upstream-compatible error and warning formatting.
pub mod error_format;
/// Terminal and log-file octal escaping, mirroring upstream `filtered_fwrite`.
pub mod escape;
mod full_fname;
mod levels;
mod log_code;
mod macros;
mod phase_timer;
mod sequence;
mod stream;
mod upstream_text;
mod verify_failure;

#[cfg(feature = "tracing")]
mod tracing_bridge;

#[cfg(feature = "tracing")]
mod tracing_macros;

pub use change_dir::{ChangeDirFailed, ChangeDirStep};
pub use config::{MAX_VERBOSITY, VerbosityConfig};
pub use context::{
    ContextGuard, DiagnosticEvent, DiagnosticSink, LogContext, Session, apply_debug_flag,
    apply_info_flag, current, debug_gte, discard_events_from, discarding_events,
    drain_error_events, drain_events, drain_events_coded, drain_events_for_daemon_log,
    drain_events_for_peer, drain_stamped_events_for_client, emit_debug, emit_debug_coded,
    emit_info, emit_info_bytes, emit_info_coded, emit_line, emit_warning, enter, finfo_suppressed,
    flush_buffered, groups_counts, info_gte, init, limit_output_verbosity, set_groups_counts,
    set_quiet, xfer_error_reported,
};
#[cfg(windows)]
pub use cygwin_errno::ERROR_DISK_FULL;
pub use errno_text::{
    errno_in_message, rsyserr, rsyserr_io, strerror, upstream_errno, upstream_errno_text,
    upstream_strerror,
};
pub use error_format::{
    file_basename, format_rsync_error, format_rsync_warning, strip_repo_prefix,
};
pub use full_fname::{full_fname, slash_path};
pub use levels::{DebugFlag, DebugLevels, InfoFlag, InfoLevels};
pub use log_code::{LogCode, ParseLogCodeError};
pub use phase_timer::PhaseTimer;
pub use sequence::{Sequence, Stamped};
pub use stream::{BadLogCode, MessageStream, Msgs2Stderr, StreamContext, message_stream};
pub use upstream_text::{comma_dnum, comma_num, permstring, timestring_at_offset, unit_num};
pub use verify_failure::{VerifyFailure, verification_failure};

#[cfg(feature = "tracing")]
pub use tracing_bridge::{RsyncLayer, init_tracing};
