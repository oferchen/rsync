//! Transfer operation helpers for separating request and response phases.
//!
//! This module provides helpers to break down the synchronous file transfer loop
//! into distinct request and response phases, enabling pipelined transfers.
//!
//! # Architecture
//!
//! A file transfer consists of two phases:
//!
//! 1. **Request phase**: Send NDX + iflags + sum_head + signature to sender
//! 2. **Response phase**: Read echoed attributes + apply delta + verify checksum
//!
//! By separating these phases, we enable pipelining: sending multiple requests
//! before waiting for responses.
//!
//! # Submodules
//!
//! - `request` - Sends file transfer requests (NDX + iflags + signature) to the sender.
//! - `response` - Synchronous response processing with direct disk I/O.
//! - `streaming` - Streaming response processing via SPSC channel to a disk commit thread.
//!
//! # Protocol Flow
//!
//! ```text
//! Receiver (us)                         Sender
//! ─────────────                         ──────
//! NDX + iflags + sum_head ───────────▶
//!                                       Echo NDX + iflags + sum_head
//!                          ◀─────────── Delta tokens
//!                          ◀─────────── File checksum
//! ```
//!
//! # Upstream Reference
//!
//! - `generator.c:recv_generator()` - Sends file indices and signatures
//! - `sender.c:send_files()` - Receives requests, sends deltas
//! - `receiver.c:recv_files()` - Receives deltas, applies them

mod request;
mod streaming;
mod token_loop;
pub mod wire_basis;

use std::io::{self, Read};
use std::num::NonZeroU8;
use std::path::PathBuf;

use protocol::ProtocolVersion;

use crate::reader::ServerReader;
use crate::receiver::SumHead;

pub use self::request::{send_file_request, send_file_request_xattr};
pub use self::streaming::{ResponseProgress, StreamingResult, process_file_response_streaming};
pub use crate::token_reader::TokenReader;

/// Configuration for sending file transfer requests and processing responses.
///
/// Groups protocol version, checksum parameters, and write options into a
/// single struct shared between [`send_file_request`] and [`process_file_response_streaming`].
#[derive(Debug)]
pub struct RequestConfig {
    /// Protocol version for encoding.
    pub protocol: ProtocolVersion,
    /// Whether to write iflags (protocol >= 29).
    pub write_iflags: bool,
    /// Checksum truncation length.
    pub checksum_length: NonZeroU8,
    /// Checksum algorithm for verification.
    pub checksum_algorithm: engine::signature::SignatureAlgorithm,
    /// Negotiated algorithms for checksum verification.
    pub negotiated_algorithms: Option<protocol::NegotiationResult>,
    /// Compatibility flags.
    pub compat_flags: Option<protocol::CompatibilityFlags>,
    /// Checksum seed from protocol setup.
    pub checksum_seed: i32,
    /// Whether to use sparse file writing.
    pub use_sparse: bool,
    /// Whether to fsync after write.
    pub do_fsync: bool,
    /// Temporary directory for staging received files before final placement.
    pub temp_dir: Option<PathBuf>,
    /// Whether to write data directly to device files (`--write-devices`).
    ///
    /// When true, device file targets are opened with `O_WRONLY` and receive
    /// delta data like regular files. Implies inplace for device targets
    /// (no temp file + rename).
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c`: `write_devices && IS_DEVICE(st.st_mode)` - open device for writing
    pub write_devices: bool,
    /// Update destination files in place without temp-file + rename (`--inplace`).
    ///
    /// When true, delta data is written directly to the destination file.
    /// The destination file is opened for writing (create if needed) and
    /// truncated to the target size after delta application completes.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1212-1231`: opens destination directly when inplace
    pub inplace: bool,
    /// Per-file inplace for partial-dir basis files (CF_INPLACE_PARTIAL_DIR).
    ///
    /// When true, files whose basis type is `PartialDir` are written in-place.
    /// Combined with `fnamecmp_type` from sender attrs to make per-file decisions.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1153`: `one_inplace = inplace_partial && partial_dir && ...`
    pub inplace_partial: bool,
    /// Whether permissions are preserved (`--perms`).
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1197` - `dest_mode()` runs only `if (!preserve_perms)`
    pub preserve_perms: bool,
    /// The partial dir in effect (`--partial-dir`, or the implied `.~tmp~` of
    /// `--delay-updates`), or `None` when there is none.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1012`: `partialptr = partial_dir ? partial_dir_fname(fname) : fname`
    /// - `receiver.c:1153`: the `partial_dir` term of `one_inplace`.
    pub partial_dir: Option<PathBuf>,
    /// Whether this receiver serves a daemon module (upstream `am_daemon`).
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1117-1121`: a daemon that negotiated in-place partial
    ///   updates exits when the partial-dir basis does not open.
    pub am_daemon: bool,
    /// Policy controlling io_uring usage for file I/O (`--io-uring` / `--no-io-uring`).
    pub io_uring_policy: fast_io::IoUringPolicy,
    /// Optional override for the io_uring submission queue depth (`--io-uring-depth=N`).
    ///
    /// `None` keeps the default
    /// ([`fast_io::IoUringConfig::sq_entries`]). `Some(n)` overrides the
    /// default with a power-of-two value previously validated via
    /// [`fast_io::validate_io_uring_depth`].
    pub io_uring_depth: Option<u32>,
    /// Whether xattr preservation is active (`-X` / `--xattrs`).
    ///
    /// When true, the sender may include `ITEM_REPORT_XATTR` in iflags with
    /// abbreviated xattr value data following the standard attributes.
    pub preserve_xattrs: bool,
    /// Whether xattr hardlink optimization is active (`CF_AVOID_XATTR_OPTIM`).
    ///
    /// When true and the item has both `ITEM_XNAME_FOLLOWS` and
    /// `ITEM_LOCAL_CHANGE`, the xattr exchange is skipped for that item.
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c` - `want_xattr_optim` set from capability negotiation
    pub want_xattr_optim: bool,
    /// Whether append mode is active (`--append`).
    ///
    /// When true, signature blocks are NOT written after sum_head. The sender
    /// uses sum_head fields to calculate existing file length and only sends
    /// data appended beyond that point.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:792-793` - generator skips writing signature blocks in append mode
    /// - `sender.c:354-359` - `receive_sums()` returns early without reading blocks
    pub append: bool,
    /// Whether append-verify mode is active (`--append-verify`, append_mode == 2).
    ///
    /// When true the receiver folds the existing on-disk prefix into the
    /// whole-file checksum so a corrupted prefix fails verification and triggers
    /// a re-transmit. Plain `--append` trusts the prefix and never sums it.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:524-540` - `if (append_mode == 2)` prefix `sum_update`
    pub append_verify: bool,
}

impl RequestConfig {
    /// Whether the receiver must capture the basis stat `dest_mode()` reads.
    ///
    /// Only `dest_mode()` reads it, and upstream runs `dest_mode()` only
    /// without `--perms`; under `-a` the capture would cost a lookup per file
    /// for nothing.
    ///
    /// upstream: receiver.c:1197-1208 `if (!preserve_perms) ... dest_mode()`
    #[must_use]
    pub const fn needs_dest_mode_basis(&self) -> bool {
        !self.preserve_perms
    }

    /// Creates a [`TokenReader`] matching the negotiated compression algorithm.
    ///
    /// Returns a compressed token reader when the negotiated algorithms include
    /// a supported compression algorithm, otherwise a plain 4-byte LE token reader.
    ///
    /// The returned reader must be reused across all files in a transfer session.
    /// For zstd, upstream rsync uses a single continuous stream - the decompression
    /// context must persist across file boundaries. Call [`TokenReader::reset()`]
    /// between files to reset per-file state while preserving the stream context.
    ///
    /// # Upstream Reference
    ///
    /// - `token.c:1100` - `recv_token()` selects plain or compressed based on `-z`
    /// - `token.c:866-868` - zstd `r_init` only resets `rx_token`, not the DCtx
    ///
    /// # Errors
    ///
    /// Propagates the `io::Error` from [`TokenReader::new`] when the
    /// underlying compressed-token decoder fails to initialize.
    pub fn create_token_reader(&self) -> std::io::Result<TokenReader> {
        let compression = self.negotiated_algorithms.map(|n| n.compression);
        TokenReader::new(compression, u32::from(self.protocol.as_u8()))
    }
}

/// Context for processing a file transfer response from the sender.
///
/// Wraps a [`RequestConfig`] reference so that [`process_file_response_streaming`] can
/// access protocol parameters, checksum settings, and sparse-write options
/// without requiring them as individual function arguments.
pub struct ResponseContext<'a> {
    /// Protocol and checksum configuration shared with the request phase.
    pub config: &'a RequestConfig,
    /// SEC-1.e parent-dirfd carrier rooted at the destination tree.
    ///
    /// Threaded through to the per-entry response processing so the
    /// SEC-1.f-j cutover sites can resolve relative names against a
    /// sandboxed dirfd via `*at` syscalls instead of re-walking paths
    /// through the kernel. Held as `&Arc` rather than `&DirSandbox` so
    /// SEC-1.r anchor sites (the temp-file Drop guard) can clone the
    /// carrier into a stable handle that outlives this borrow. `None`
    /// when the receiver could not open the destination root (e.g. it
    /// does not exist yet).
    #[cfg(unix)]
    pub sandbox: Option<&'a std::sync::Arc<fast_io::DirSandbox>>,
    /// Destination tree root anchor for the SEC-1.j leaf-rename detector.
    ///
    /// `process_file_response_streaming` uses this together with `sandbox` to route
    /// the temp -> final rename through `renameat(dirfd, leaf, dirfd,
    /// leaf)` when both the temp and final names are single-component
    /// leaves beneath this root, so a TOCTOU symlink swap on either leaf
    /// cannot redirect the commit. Multi-component / cross-tree cases
    /// keep the path-based fallback. `None` when no anchor is available.
    #[cfg(unix)]
    pub dest_dir: Option<&'a std::path::Path>,
    /// Operator inputs for resolving a peer-supplied alternate-basis selector.
    ///
    /// upstream: `receiver.c:1025-1062` - `recv_files()` rebuilds the basis path
    /// from the wire `(fnamecmp_type, xname)` pair for the fuzzy and alt-dest
    /// types. See [`wire_basis::WireBasis`].
    pub wire_basis: wire_basis::WireBasis<'a>,
}

impl ResponseContext<'_> {
    /// Opens the delta basis, anchored beneath the destination sandbox when
    /// the basis lies inside the destination tree.
    ///
    /// upstream: receiver.c:1086-1093 - a basis in the entry's own directory
    /// opens via `held_dfd_for()` + `do_open_atfd()`, never by path.
    fn open_basis_map(&self, path: &std::path::Path) -> io::Result<crate::map_file::MapFile> {
        #[cfg(unix)]
        if let (Some(sandbox), Some(dest_dir)) = (self.sandbox, self.dest_dir)
            && let Ok(relative) = path.strip_prefix(dest_dir)
        {
            let file = fast_io::open_basis_via_sandbox_or_fallback(
                Some(sandbox),
                dest_dir,
                relative,
                path,
            )?;
            return crate::map_file::MapFile::from_file(file);
        }
        crate::map_file::MapFile::open(path)
    }

    /// Opens the delta basis, or returns `None` when it does not open - the
    /// file is then received without a basis, as upstream receives it with
    /// `fd1 == -1`. A match token arriving without a basis is still the
    /// protocol error [`block_match_without_basis`] reports.
    ///
    /// upstream: receiver.c:1083-1087 opens a relative `--partial-dir` basis
    /// with `secure_relative_open()`; receiver.c:1110-1122 drops a refused one
    /// back to `fnamecmp = fname` and receiver.c:1158-1160 continues with no
    /// basis whenever `fd1 == -1`.
    fn open_delta_basis(
        &self,
        file_path: &std::path::Path,
        path: &std::path::Path,
    ) -> Option<crate::map_file::MapFile> {
        let relative_partial_dir = self.config.partial_dir.as_deref().filter(|dir| {
            dir.is_relative()
                && crate::temp_guard::partial_dir_fname(file_path, dir).as_deref() == Some(path)
        });
        match relative_partial_dir {
            Some(dir) => crate::receiver::basis::open_relative_partial(
                #[cfg(unix)]
                self.sandbox
                    .zip(self.dest_dir)
                    .map(|(sandbox, dest_dir)| (sandbox.as_ref(), dest_dir)),
                dir,
                path,
            )
            .and_then(crate::map_file::MapFile::from_file),
            None => self.open_basis_map(path),
        }
        .ok()
    }
}

impl ResponseContext<'_> {
    /// Names the file being received the way upstream's receiver does.
    ///
    /// Upstream has `chdir`ed into the destination root, so `full_fname()`
    /// prefixes the flist-relative name with that directory (and appends
    /// ` (in MODULE)` for a daemon).
    fn full_fname(&self, receiver: &crate::receiver::ReceiverContext) -> String {
        #[cfg(unix)]
        let dest_root = self.dest_dir;
        #[cfg(not(unix))]
        let dest_root = None;
        receiver.full_fname(self.wire_basis.entry_relative_path, dest_root)
    }
}

/// The error for a block-match token that arrives while no basis is mapped.
///
/// The generator told the sender a basis existed, but the receiver has none
/// to copy from, so honouring the match would leave a hole in the output. The
/// peer is inconsistent with its own handshake, which upstream treats as a
/// protocol error rather than a per-file failure.
///
/// upstream: receiver.c:616-620 receive_data() - `rprintf(FERROR, "got a
/// block match with no basis file for %s [%s]\n", full_fname(fname),
/// who_am_i()); exit_cleanup(RERR_PROTOCOL);`
pub(crate) fn block_match_without_basis(file: &str) -> io::Error {
    protocol::protocol_violation(format!(
        "got a block match with no basis file for {file} [receiver]"
    ))
}

/// Upstream's fallback when the sender named the partial-dir file as the basis
/// and it did not open: the destination name becomes the basis name, with no
/// basis open. A daemon that negotiated in-place partial updates refuses the
/// peer instead and exits with `RERR_PROTOCOL`.
///
/// upstream: receiver.c:1109-1123
pub(crate) fn unopened_partial_basis_fallback(
    config: &RequestConfig,
    file_path: &std::path::Path,
    fname: &std::path::Path,
) -> io::Result<std::path::PathBuf> {
    if config.am_daemon && config.inplace_partial {
        return Err(protocol::protocol_violation(format!(
            "rsync: refusing unconfined partial basis for {}",
            fname.display()
        )));
    }
    Ok(file_path.to_path_buf())
}

/// Upstream's `one_inplace`, less its `fd1 != -1` term: the negotiated
/// `CF_INPLACE_PARTIAL_DIR` capability, a partial dir in effect on this
/// receiver, and a basis the sender reports as the partial-dir file.
///
/// `inplace_partial` is the negotiated capability alone, so a peer that claims
/// a partial-dir basis cannot turn off `--inplace` on a receiver with no
/// partial dir. The streaming receiver adds the `fd1 != -1` term once it knows
/// whether the basis opened.
///
/// upstream: rsync-3.5.2/receiver.c:1153-1155
fn is_one_inplace(
    inplace_partial: bool,
    partial_dir: bool,
    fnamecmp_type: Option<protocol::FnameCmpType>,
) -> bool {
    inplace_partial && partial_dir && fnamecmp_type == Some(protocol::FnameCmpType::PartialDir)
}

/// Upstream's `updating_basis_or_equiv`: the output holds the basis bytes,
/// so a matched block already at its output offset is seeked past instead of
/// rewritten. That is a `one_inplace` update, or `--inplace` with the
/// destination as its own basis or with the `--backup` pre-image copy of it
/// (`FNAMECMP_BACKUP`), whose bytes the destination still holds at every
/// offset not yet written.
///
/// upstream: rsync-3.5.2/receiver.c:1156-1157
pub(crate) fn updates_basis_in_place(
    one_inplace: bool,
    inplace: bool,
    basis_is_backup: bool,
    basis: Option<&std::path::Path>,
    output: &std::path::Path,
) -> bool {
    one_inplace || (inplace && (basis == Some(output) || basis_is_backup))
}

/// Decides whether the receiver writes this file straight to its final
/// destination (inplace) instead of a temp file renamed on commit.
///
/// `--inplace` and `--append` write to the destination in place, preserving
/// existing content (append implies inplace, and the sender only transmits the
/// data beyond the existing length).
///
/// A `one_inplace` update ([`is_one_inplace`]) returns `false`: it is written
/// in place too, but into the partial-dir basis, never the destination
/// (`BeginMessage::one_inplace_target`). `--inplace`/`--append` with
/// `--partial-dir` is rejected during config validation, so on this receiver
/// the two cannot both be true.
///
/// # Upstream Reference
///
/// `inplace` already carries `--append`: `ServerConfig::apply_append_implies_inplace`
/// materialises upstream's `options.c:2419` promotion before the transfer starts,
/// so this reads the single flag exactly as `receiver.c:1212` does.
///
/// - `rsync-3.5.2/receiver.c:1212-1213` - `if (inplace || one_inplace)`, then
///   `fnametmp = one_inplace ? partialptr : fname`.
fn resolve_use_inplace(
    inplace: bool,
    inplace_partial: bool,
    partial_dir: bool,
    fnamecmp_type: Option<protocol::FnameCmpType>,
) -> bool {
    inplace && !is_one_inplace(inplace_partial, partial_dir, fnamecmp_type)
}

/// Keeps a wire-named basis only if it opens as a regular file.
///
/// Upstream opens the selected basis and then drops it unless `fstat` reports a
/// regular file, falling back to a no-basis (whole-file) update rather than
/// failing the transfer. The open itself is the confined
/// [`fast_io::open_basis_nofollow`] the local basis selection already uses, so a
/// symlinked leaf is refused here exactly as it is there.
///
/// # Upstream Reference
///
/// - `receiver.c:1158-1160` - `fd1 == -1` leaves `st.st_size = 0`, i.e. no basis
/// - `receiver.c:1191-1194` - `!S_ISREG(st.st_mode)` closes the fd and clears it
pub(crate) fn usable_basis(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let file = fast_io::open_basis_nofollow(path).ok()?;
    file.metadata().ok()?.is_file().then(|| path.to_path_buf())
}

/// Opens a basis for a receiver that reads it itself, beneath the
/// destination sandbox when the basis lies inside the destination, and keeps
/// it only if it is a regular file. A refused or failed open is no basis.
///
/// upstream: receiver.c:1080-1108 opens `fnamecmp` relative to the
/// destination it entered (`held_dfd_for()` + `do_open_atfd()`, or
/// `secure_relative_open()` for a partial dir), never by path;
/// receiver.c:1158-1160 and :1191-1194 continue with no basis when the open
/// fails or does not name a regular file.
#[cfg(unix)]
pub(crate) fn open_usable_basis(
    sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &std::path::Path,
    path: &std::path::Path,
) -> Option<std::fs::File> {
    let file = match (sandbox, path.strip_prefix(dest_dir)) {
        (Some(sandbox), Ok(relative)) => {
            fast_io::open_basis_via_sandbox_or_fallback(Some(sandbox), dest_dir, relative, path)
        }
        _ => fast_io::open_basis_nofollow(path),
    }
    .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

/// Outcome of reading and validating one response header.
///
/// A sender answers a request either with the file's attributes and delta
/// (`Header`) or, when it cannot open the file, with a `MSG_NO_SEND` decline
/// (`Declined`). The decline is surfaced before `pending` is consumed, so the
/// front request is handed back intact: the caller retires the declined entry
/// by NDX, which - against an upstream sender - may name a still-outstanding
/// later request rather than the awaited front.
///
/// upstream: io.c:1232-1281 `got_flist_entry_status(FES_NO_SEND, ndx)`.
pub(crate) enum HeaderOutcome {
    /// The awaited file's validated response header.
    Header(ResponseHeader),
    /// The sender declined a file; `pending` is the untouched front request and
    /// `ndx` is the declined file's wire index.
    Declined {
        pending: crate::pipeline::PendingTransfer,
        ndx: i32,
    },
    /// The sender sent `NDX_DONE` where a response was awaited: its next phase
    /// boundary, which ends the pass whatever is still outstanding.
    ///
    /// upstream: receiver.c:852-876 - `recv_files()` reads `NDX_DONE` as a
    /// phase advance and tracks no outstanding requests.
    PhaseEnd,
}

/// Reads and validates the echoed NDX and sum_head from the sender response.
///
/// Returns [`HeaderOutcome::Header`] with the file path, basis path, signature,
/// target size, sender attributes, and inplace flag; or
/// [`HeaderOutcome::Declined`] when the sender answered with `MSG_NO_SEND`.
///
/// # Errors
///
/// Returns an error if the echoed NDX does not match the expected value.
fn read_response_header<R: Read>(
    reader: &mut ServerReader<R>,
    ndx_codec: &mut impl protocol::codec::NdxCodec,
    pending: crate::pipeline::PendingTransfer,
    ctx: &ResponseContext<'_>,
    flist_sink: &mut impl crate::receiver::ndx_stream::FlistMarkerSink,
) -> io::Result<HeaderOutcome> {
    let expected_ndx = pending.ndx();

    // upstream: rsync.c:323-448 `read_ndx_and_attrs()`. The NDX must be read
    // through the marker-aware primitive, not the combined
    // `read_with_codec_xattr` helper: `rsync.c:336-337` returns at `NDX_DONE`
    // *before* consuming any attribute byte, and `NDX_DONE` is a single 0x00 at
    // protocol >= 30. Reading the tail unconditionally would block in
    // `read_exact` for two `iflags` bytes the peer never sends - see the note on
    // `SenderAttrs::read_attrs_after_ndx`, which was split out for exactly this.
    //
    // The sink is the receiver's own context, which owns `file_list`,
    // `ndx_segments` and `flist_eof`, so a sub-list marker arriving mid-response
    // is receivable rather than fatal. Nothing widens on its own: the sink's
    // `inc_recurse()` reads the negotiated compatibility flags, so a peer that
    // never negotiated INC_RECURSE still trips the `rsync.c:344` gate on every
    // marker, exactly as this driver behaved before. `last_file_ndx` is
    // diagnostic context for that error only; it is not a classification input.
    let read = crate::receiver::ndx_stream::read_ndx_and_attrs(
        reader,
        ndx_codec,
        flist_sink,
        ctx.config.preserve_xattrs,
        ctx.config.want_xattr_optim,
    );
    let (echoed_ndx, sender_attrs) = match read {
        Ok(Some(pair)) => pair,
        // upstream: rsync.c:336-337 - `NDX_DONE` ends the phase before any
        // attribute byte is read, and receiver.c:852-876 takes it as the
        // sender's phase boundary even with a request unanswered.
        Ok(None) => return Ok(HeaderOutcome::PhaseEnd),
        Err(err) => {
            // upstream: io.c:1854-1863 -> got_flist_entry_status(FES_NO_SEND, ndx)
            // retires the declined entry by index. The sender emits MSG_NO_SEND
            // the moment it fails to open a file (sender.c:670,725,753), which -
            // against an upstream sender - can name a still-outstanding later
            // request while this front is awaited. Hand `pending` back untouched
            // so the caller retires the named entry by NDX instead of aborting;
            // the front's response is still coming when the decline is not it.
            if let Some(ndx) = crate::reader::FileDeclinedError::declined_ndx(&err) {
                return Ok(HeaderOutcome::Declined { ndx, pending });
            }
            return Err(err);
        }
    };

    // upstream: receiver.c:887-897 - `recv_files()` tests `F_IS_ACTIVE` on the
    // entry the peer's index resolves to, before doing anything else with it. A
    // peer that sent a duplicate name had one of the two slots `clear_file()`d
    // by `flist_sort_and_clean()`; naming that slot again yields an entry with
    // no name, which upstream would deref. This gate sits ABOVE the ordering
    // comparison so the specific fault wins over the generic one: a cleared
    // index is reported as cleared, not as "echoed the wrong NDX".
    if !flist_sink.ndx_is_active(echoed_ndx) {
        return Err(crate::receiver::ndx_stream::cleared_file_index(echoed_ndx));
    }

    // upstream: sender.c emits responses in NDX order; out-of-order is a protocol violation.
    if echoed_ndx != expected_ndx {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "sender echoed NDX {echoed_ndx} but expected {expected_ndx} - protocol violation"
            ),
        ));
    }

    // upstream: receiver.c:995 remember_initial_stats() - a `%b` log field
    // counts the payload read from here on: sum head, tokens and file sum.
    let data_read_start = reader.data_read();
    // The echoed sum_head carries the existing file length used for the append mode offset.
    let echoed_sum_head = SumHead::read(reader)?;

    let (file_path, local_basis_path, signature, target_size) = pending.into_parts();

    let partial_dir_basis = sender_attrs.fnamecmp_type == Some(protocol::FnameCmpType::PartialDir);
    let basis_path = if partial_dir_basis {
        // upstream: receiver.c:1012, :1019-1020 - the sender's selector names
        // `partialptr` as the basis, whatever the local lookup chose. Without
        // a partial dir `partialptr` is the destination itself.
        match ctx.config.partial_dir.as_deref() {
            Some(dir) => crate::temp_guard::partial_dir_fname(&file_path, dir),
            None => Some(file_path.clone()),
        }
    } else {
        // upstream: receiver.c:1025-1062 - a fuzzy or alt-dest selector names
        // the basis on the wire, and the receiver joins the sanitized xname to
        // the operator's basedir rather than reusing its own choice. The other
        // basis types keep the locally selected path.
        match ctx.wire_basis.resolve(
            sender_attrs.fnamecmp_type,
            sender_attrs.xname.as_deref(),
            &file_path,
        )? {
            Some(named) => usable_basis(&named).or(local_basis_path),
            None => local_basis_path,
        }
    };

    let has_partial_dir = ctx.config.partial_dir.is_some();
    let use_inplace = resolve_use_inplace(
        ctx.config.inplace,
        ctx.config.inplace_partial,
        has_partial_dir,
        sender_attrs.fnamecmp_type,
    );
    let one_inplace = basis_path.is_some()
        && is_one_inplace(
            ctx.config.inplace_partial,
            has_partial_dir,
            sender_attrs.fnamecmp_type,
        );

    // upstream: receiver.c:524-549 - in append mode, seek output fd to existing file length
    // (derived from echoed sum_head) before writing new data
    let append_offset = if ctx.config.append {
        echoed_sum_head.flength()
    } else {
        0
    };

    Ok(HeaderOutcome::Header(ResponseHeader {
        file_path,
        basis_path,
        signature,
        sum_head: echoed_sum_head,
        target_size,
        use_inplace,
        one_inplace,
        partial_dir_basis,
        basis_is_backup: sender_attrs.fnamecmp_type == Some(protocol::FnameCmpType::Backup),
        append_offset,
        xattr_values: sender_attrs.xattr_values,
        data_read_start,
    }))
}

/// Parsed response header from the sender after NDX and sum_head validation.
pub(crate) struct ResponseHeader {
    /// Destination file path.
    file_path: std::path::PathBuf,
    /// Optional basis file path for delta transfers.
    basis_path: Option<std::path::PathBuf>,
    /// Optional file signature for delta matching.
    signature: Option<engine::signature::FileSignature>,
    /// The sum head the sender echoed, which every block-match token is
    /// resolved through (receiver.c:510 `read_sum_head()`, :584-593).
    sum_head: SumHead,
    /// Expected final file size.
    target_size: u64,
    /// Whether to write directly to the destination (inplace mode).
    use_inplace: bool,
    /// Whether upstream's `one_inplace` applies to the named basis, less the
    /// check that it opens ([`is_one_inplace`]).
    one_inplace: bool,
    /// Whether the sender named the partial-dir file as the basis
    /// (`FNAMECMP_PARTIAL_DIR`), so `basis_path` is upstream's `partialptr`.
    partial_dir_basis: bool,
    /// Whether the basis is the `--inplace --backup` pre-image copy
    /// (`FNAMECMP_BACKUP`, generator.c:2371-2399).
    basis_is_backup: bool,
    /// Byte offset at which to start writing in append mode.
    ///
    /// Derived from the echoed sum_head: existing file length that the sender
    /// skipped. Zero when not in append mode.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:544-545` - `offset = sum.flength; do_lseek(fd, offset, SEEK_SET)`
    append_offset: u64,
    /// Abbreviated xattr values from the sender (1-based num, value pairs).
    ///
    /// Non-empty only when the sender included `ITEM_REPORT_XATTR` in iflags.
    xattr_values: Vec<(i32, Vec<u8>)>,
    /// `ServerReader::data_read()` just before the sum head was read.
    data_read_start: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::SenderAttrs;

    #[test]
    fn resolve_use_inplace_writes_to_destination_for_inplace() {
        // upstream: receiver.c:1212 - `inplace` selects the live destination as
        // the write target. `--append` reaches this through the same flag,
        // promoted by apply_append_implies_inplace (options.c:2561).
        assert!(resolve_use_inplace(true, false, false, None));
    }

    #[test]
    fn resolve_use_inplace_temp_rename_without_inplace_flags() {
        assert!(!resolve_use_inplace(false, false, false, None));
        assert!(!resolve_use_inplace(
            false,
            false,
            false,
            Some(protocol::FnameCmpType::Fname)
        ));
    }

    #[test]
    fn resolve_use_inplace_partial_dir_resume_stays_temp_rename() {
        // A one_inplace update (inplace_partial negotiated + partial-dir basis)
        // never writes the destination in place: its in-place target is the
        // partial-dir file (BeginMessage::one_inplace_target).
        // upstream: receiver.c:1212-1213 write one_inplace to partialptr, never fname.
        assert!(!resolve_use_inplace(
            false,
            true,
            true,
            Some(protocol::FnameCmpType::PartialDir)
        ));
        // A non-partial-dir basis with the capability negotiated (e.g. a fresh
        // or exact-name transfer) is likewise temp+rename.
        assert!(!resolve_use_inplace(
            false,
            true,
            true,
            Some(protocol::FnameCmpType::Fname)
        ));
        assert!(!resolve_use_inplace(false, true, true, None));
    }
    /// A one_inplace update reads and writes the same partial file, so a
    /// block the sender matches at its own offset must be skipped, not
    /// rewritten; an ordinary temp output never updates its basis.
    #[test]
    fn one_inplace_updates_its_basis_in_place() {
        let partial = std::path::Path::new("pd/f");
        let dest = std::path::Path::new("f");
        assert!(updates_basis_in_place(
            true,
            false,
            false,
            Some(partial),
            dest
        ));
        assert!(updates_basis_in_place(false, true, false, Some(dest), dest));
        assert!(!updates_basis_in_place(
            false,
            true,
            false,
            Some(partial),
            dest
        ));
        assert!(!updates_basis_in_place(
            false,
            false,
            false,
            Some(dest),
            dest
        ));
    }

    /// Under `--inplace --backup` the basis is the backup copy, yet the
    /// destination still holds the same bytes ahead of the write position, so
    /// a block matched at its own offset must be seeked past, not rewritten:
    /// rewriting it costs a write per matched block and, under `--sparse`,
    /// would lose the hole-preserving skip. Without `--inplace` the output is
    /// a fresh temp file and every block must be written.
    ///
    /// upstream: receiver.c:1156-1157 - `fnamecmp_type == FNAMECMP_BACKUP`
    #[test]
    fn inplace_backup_basis_updates_the_destination_in_place() {
        let backup = std::path::Path::new("f~");
        let dest = std::path::Path::new("f");
        assert!(updates_basis_in_place(
            false,
            true,
            true,
            Some(backup),
            dest
        ));
        assert!(!updates_basis_in_place(
            false,
            false,
            true,
            Some(backup),
            dest
        ));
    }

    #[test]
    fn resolve_use_inplace_partial_dir_claim_without_partial_dir_keeps_inplace() {
        // upstream: receiver.c:1153 - one_inplace needs a local partial_dir. With
        // none, partialptr is fname (receiver.c:1012), so a peer that labels the
        // basis FNAMECMP_PARTIAL_DIR still gets an --inplace write to the
        // destination, not a temp+rename.
        assert!(resolve_use_inplace(
            true,
            true,
            false,
            Some(protocol::FnameCmpType::PartialDir)
        ));
    }

    #[test]
    fn request_config_debug() {
        let protocol = ProtocolVersion::from_supported(31).expect("31 is supported");
        let config = RequestConfig {
            protocol,
            write_iflags: true,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: engine::signature::SignatureAlgorithm::Md4,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
            use_sparse: false,
            do_fsync: false,
            temp_dir: None,
            write_devices: false,
            inplace: false,
            inplace_partial: false,
            preserve_perms: false,
            partial_dir: None,
            am_daemon: false,
            io_uring_policy: fast_io::IoUringPolicy::Auto,
            io_uring_depth: None,
            preserve_xattrs: false,
            want_xattr_optim: false,
            append: false,
            append_verify: false,
        };
        let debug_str = format!("{config:?}");
        assert!(debug_str.contains("RequestConfig"));
    }

    /// Builds a minimal protocol-31 `RequestConfig` with iflags enabled.
    // WHY: only dest_mode() reads the basis stat, and upstream runs it only
    // without --perms (receiver.c:1197-1208); under -a capturing it would
    // cost a lookup per file for nothing.
    #[test]
    fn the_basis_stat_is_captured_only_when_dest_mode_runs() {
        let mut config = iflags_request_config();
        config.preserve_perms = true;
        assert!(!config.needs_dest_mode_basis());
        config.preserve_perms = false;
        assert!(config.needs_dest_mode_basis());
    }

    fn iflags_request_config() -> RequestConfig {
        RequestConfig {
            protocol: ProtocolVersion::from_supported(31).expect("31 is supported"),
            write_iflags: true,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: engine::signature::SignatureAlgorithm::Md4,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
            use_sparse: false,
            do_fsync: false,
            temp_dir: None,
            write_devices: false,
            inplace: false,
            inplace_partial: false,
            preserve_perms: false,
            partial_dir: None,
            am_daemon: false,
            io_uring_policy: fast_io::IoUringPolicy::Auto,
            io_uring_depth: None,
            preserve_xattrs: false,
            want_xattr_optim: false,
            append: false,
            append_verify: false,
        }
    }

    fn request_bytes(base_iflags: u32) -> Vec<u8> {
        use protocol::codec::MonotonicNdxWriter;
        let config = iflags_request_config();
        let mut ndx_codec = MonotonicNdxWriter::new(config.protocol.as_u8());
        let mut buf: Vec<u8> = Vec::new();
        send_file_request(
            &mut buf,
            &mut ndx_codec,
            0,
            std::path::PathBuf::from("data.txt"),
            None,
            None,
            protocol::FnameCmpType::Fname,
            None,
            0,
            base_iflags,
            &config,
        )
        .expect("request encodes");
        buf
    }

    /// upstream: generator.c:2420-2429 - the generator writes the full itemize
    /// iflags to the sender, so a new-file request carries ITEM_IS_NEW (0x2000)
    /// alongside ITEM_TRANSFER (0x8000) → wire shortint 0xA000 (LE 00 A0). The
    /// sender echoes these back and prints `<f+++++++++` (#301). A bare transfer
    /// request (no diff bits) writes only 0x8000 (LE 00 80).
    #[test]
    fn new_file_request_forwards_item_is_new() {
        let new_bytes = request_bytes(
            u32::from(SenderAttrs::ITEM_TRANSFER) | crate::generator::ItemFlags::ITEM_IS_NEW,
        );
        assert!(
            new_bytes.windows(2).any(|w| w == [0x00, 0xA0]),
            "new-file request must carry ITEM_TRANSFER|ITEM_IS_NEW (0xA000): {new_bytes:02x?}"
        );

        let bare_bytes = request_bytes(u32::from(SenderAttrs::ITEM_TRANSFER));
        assert!(
            bare_bytes.windows(2).any(|w| w == [0x00, 0x80]),
            "bare request carries ITEM_TRANSFER (0x8000): {bare_bytes:02x?}"
        );
        assert!(
            !bare_bytes.windows(2).any(|w| w == [0x00, 0xA0]),
            "bare request must NOT set ITEM_IS_NEW: {bare_bytes:02x?}"
        );
    }

    /// The trailing-field bits (BASIS/XNAME) must never leak from `base_iflags`
    /// into the wire shortint, since this call site re-derives them from
    /// `fnamecmp_type`/`xname` and owns the bytes they demand. ITEM_REPORT_XATTR
    /// is dropped here only because `request_bytes` runs with `-X` off; with
    /// `preserve_xattrs` false, upstream itemize() never sets it either
    /// (generator.c:571-575, 579-580).
    #[test]
    fn base_iflags_managed_bits_are_masked_off() {
        // Deliberately pollute base_iflags with the trailing-field bits and the
        // xattr bit that only survives under preserve_xattrs.
        let polluted = u32::from(
            SenderAttrs::ITEM_TRANSFER
                | SenderAttrs::ITEM_REPORT_XATTR
                | SenderAttrs::ITEM_BASIS_TYPE_FOLLOWS
                | SenderAttrs::ITEM_XNAME_FOLLOWS,
        );
        let bytes = request_bytes(polluted);
        // Only ITEM_TRANSFER (0x8000, LE 00 80) survives: BASIS/XNAME are managed
        // trailing-field bits and XATTR is gated off by preserve_xattrs = false.
        assert!(
            bytes.windows(2).any(|w| w == [0x00, 0x80]),
            "masked request keeps ITEM_TRANSFER only: {bytes:02x?}"
        );
        assert!(
            !bytes.windows(2).any(|w| w == [0x00, 0x81]),
            "xattr bit must stay off without -X: {bytes:02x?}"
        );
    }

    /// upstream: generator.c:624 `iflags &= 0xffff` keeps ITEM_REPORT_XATTR
    /// (1<<8). A push of a file whose xattrs differ carries the bit into the
    /// wire shortint (0x8100, LE 00 81) so the row prints `<f.s......x`, and the
    /// terminating xattr-request byte follows it (send_xattr_request writes
    /// `write_byte(0)` when no abbreviated value is outstanding). Pre-fix code
    /// masked the bit off unconditionally, dropping the `x` column on the push.
    #[test]
    fn xattr_diff_bit_survives_on_push() {
        use protocol::codec::MonotonicNdxWriter;
        let mut config = iflags_request_config();
        config.preserve_xattrs = true;
        let mut ndx_codec = MonotonicNdxWriter::new(config.protocol.as_u8());
        let mut bytes: Vec<u8> = Vec::new();
        // base_iflags as itemize_existing_flags would produce it for a
        // transferred file whose destination xattrs differ: ITEM_TRANSFER plus
        // the xattr value-diff bit.
        let base = u32::from(SenderAttrs::ITEM_TRANSFER | SenderAttrs::ITEM_REPORT_XATTR);
        send_file_request(
            &mut bytes,
            &mut ndx_codec,
            0,
            std::path::PathBuf::from("data.txt"),
            None,
            None,
            protocol::FnameCmpType::Fname,
            None,
            0,
            base,
            &config,
        )
        .expect("request encodes");
        assert!(
            bytes.windows(2).any(|w| w == [0x00, 0x81]),
            "push request must carry ITEM_TRANSFER|ITEM_REPORT_XATTR (0x8100): {bytes:02x?}"
        );
    }

    /// Encodes a bare (no-signature) file request with the given basis type and
    /// optional xname, returning the wire bytes.
    fn request_bytes_basis(fnamecmp_type: protocol::FnameCmpType, xname: Option<&[u8]>) -> Vec<u8> {
        use protocol::codec::MonotonicNdxWriter;
        let config = iflags_request_config();
        let mut ndx_codec = MonotonicNdxWriter::new(config.protocol.as_u8());
        let mut buf: Vec<u8> = Vec::new();
        send_file_request(
            &mut buf,
            &mut ndx_codec,
            0,
            std::path::PathBuf::from("data.txt"),
            None,
            None,
            fnamecmp_type,
            xname,
            0,
            u32::from(SenderAttrs::ITEM_TRANSFER),
            &config,
        )
        .expect("request encodes");
        buf
    }

    /// A fuzzy-matched basis must be advertised to the sender byte-for-byte like
    /// upstream: iflags with ITEM_TRANSFER|ITEM_BASIS_TYPE_FOLLOWS|
    /// ITEM_XNAME_FOLLOWS (0x9800), then the FNAMECMP_FUZZY byte (0x83), then the
    /// basename as a vstring. Without this the sender/receiver never learn the
    /// fuzzy basis over the wire, diverging from a real rsync generator.
    /// upstream: generator.c:2424-2427, 593-597 (iflags + fnamecmp_type + write_vstring),
    /// io.c:2520 (vstring length prefix).
    #[test]
    fn fuzzy_request_emits_fnamecmp_fuzzy_and_xname_vstring() {
        let bytes = request_bytes_basis(protocol::FnameCmpType::Fuzzy(0), Some(b"old.txt"));
        // iflags 0x9800 (LE 00 98), then 0x83, then vstring(7, "old.txt").
        let expected: &[u8] = &[
            0x00, 0x98, 0x83, 0x07, b'o', b'l', b'd', b'.', b't', b'x', b't',
        ];
        assert!(
            bytes.windows(expected.len()).any(|w| w == expected),
            "fuzzy request must carry iflags|0x83|vstring(basename): {bytes:02x?}"
        );
    }

    /// #204: an alt-dest content-differ basis found in reference dir `j` (the
    /// destination is absent) must be advertised like a real upstream generator:
    /// iflags ITEM_TRANSFER|ITEM_BASIS_TYPE_FOLLOWS (0x8800, LE 00 88), then the
    /// FNAMECMP_BASIS_DIR_LOW + j byte (0x00 for j=0), and NO xname vstring - a
    /// basis-dir tag is below FNAMECMP_FUZZY so ITEM_XNAME_FOLLOWS stays clear.
    /// Without the basis-type byte a real upstream peer sees a bare FNAME request
    /// and the wire diverges. upstream: generator.c:1230 returns
    /// FNAMECMP_BASIS_DIR_LOW + j; generator.c:2381-2382 sets ITEM_BASIS_TYPE_FOLLOWS;
    /// generator.c:2383-2384 gates ITEM_XNAME_FOLLOWS on fnamecmp_type >= FNAMECMP_FUZZY.
    #[test]
    fn basis_dir_request_emits_basis_type_byte_no_xname() {
        let bytes = request_bytes_basis(protocol::FnameCmpType::BasisDir(0), None);
        // iflags 0x8800 (LE 00 88) then the basis-dir index byte 0x00.
        let expected: &[u8] = &[0x00, 0x88, 0x00];
        assert!(
            bytes.windows(expected.len()).any(|w| w == expected),
            "basis-dir request must carry iflags 0x8800 then the index byte: {bytes:02x?}"
        );
        // ITEM_XNAME_FOLLOWS (0x9800 / 0x9000) must stay clear for a basis dir.
        assert!(
            !bytes
                .windows(2)
                .any(|w| w == [0x00, 0x98] || w == [0x00, 0x90]),
            "basis-dir request must NOT set ITEM_XNAME_FOLLOWS: {bytes:02x?}"
        );
    }

    /// #205: a `-yy` fuzzy hit from reference dir `k` is advertised as
    /// FNAMECMP_FUZZY + (k + 1) (the dest dir is fuzzy-index 0), so reference dir
    /// 0 emits byte 0x84. iflags carry ITEM_TRANSFER|ITEM_BASIS_TYPE_FOLLOWS|
    /// ITEM_XNAME_FOLLOWS (0x9800, LE 00 98), then the 0x84 tag, then the basis
    /// basename as a vstring. upstream: generator.c:903,908 (FNAMECMP_FUZZY + i),
    /// generator.c:2381-2384, 593-597 (iflags + fnamecmp_type + write_vstring).
    #[test]
    fn ref_dir_fuzzy_request_emits_fnamecmp_fuzzy_plus_index() {
        let bytes = request_bytes_basis(protocol::FnameCmpType::Fuzzy(1), Some(b"old.txt"));
        // iflags 0x9800 (LE 00 98), then 0x84, then vstring(7, "old.txt").
        let expected: &[u8] = &[
            0x00, 0x98, 0x84, 0x07, b'o', b'l', b'd', b'.', b't', b'x', b't',
        ];
        assert!(
            bytes.windows(expected.len()).any(|w| w == expected),
            "ref-dir fuzzy request must carry iflags|0x84|vstring(basename): {bytes:02x?}"
        );
    }

    /// With `--fuzzy` off (an ordinary FNAME basis) the request must be
    /// unchanged: bare ITEM_TRANSFER (0x8000, LE 00 80), no basis-type byte and
    /// no xname vstring. Guards against the fuzzy path leaking into the common
    /// case.
    #[test]
    fn fname_request_has_no_basis_byte_or_xname() {
        let bytes = request_bytes_basis(protocol::FnameCmpType::Fname, None);
        assert!(
            bytes.windows(2).any(|w| w == [0x00, 0x80]),
            "FNAME request carries bare ITEM_TRANSFER: {bytes:02x?}"
        );
        assert!(
            !bytes.contains(&0x83),
            "FNAME request must not emit the FNAMECMP_FUZZY byte: {bytes:02x?}"
        );
        // No ITEM_XNAME_FOLLOWS in the shortint (0x9000 / 0x9800 would set it).
        assert!(
            !bytes
                .windows(2)
                .any(|w| w == [0x00, 0x98] || w == [0x00, 0x90]),
            "FNAME request must not set ITEM_XNAME_FOLLOWS: {bytes:02x?}"
        );
    }

    /// Builds a protocol-31 receiver whose file list holds `names`, with the
    /// entry at `cleared_ndx` (if any) turned into the tombstone
    /// `flist_sort_and_clean()` leaves behind for a dropped duplicate.
    fn receiver_with_file_list(
        names: &[&str],
        cleared_ndx: Option<usize>,
    ) -> crate::receiver::ReceiverContext {
        use protocol::flist::FileEntry;

        let mut entries: Vec<FileEntry> = names
            .iter()
            .map(|name| FileEntry::new_file(std::path::PathBuf::from(*name), 0, 0o100644))
            .collect();
        if let Some(ndx) = cleared_ndx {
            entries[ndx].tombstone();
        }
        receiver_with_entries(entries)
    }

    /// Builds a protocol-31 receiver over an arbitrary pre-built file list, for
    /// fixtures that need non-regular entry modes.
    fn receiver_with_entries(
        entries: Vec<protocol::flist::FileEntry>,
    ) -> crate::receiver::ReceiverContext {
        use crate::config::ServerConfig;
        use crate::handshake::HandshakeResult;

        let protocol = ProtocolVersion::from_supported(31).expect("31 is supported");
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
            role: crate::role::ServerRole::Receiver,
            protocol,
            flag_string: "-logDtpre.".to_owned(),
            args: vec![std::ffi::OsString::from(".")],
            ..Default::default()
        };
        let mut ctx = crate::receiver::ReceiverContext::new_for_test(&handshake, config);
        ctx.set_file_list_for_test(entries);
        ctx
    }

    /// Encodes one per-file echo (NDX + `iflags` + an all-zero `sum_head`) as
    /// the sender writes it, so `read_response_header` reads a complete frame.
    fn echo_bytes_with_iflags(ndx: i32, iflags: u16) -> Vec<u8> {
        use protocol::codec::{MonotonicNdxWriter, NdxCodec};
        let mut wire = Vec::new();
        let mut codec = MonotonicNdxWriter::new(31);
        codec.write_ndx(&mut wire, ndx).expect("ndx encodes");
        wire.extend_from_slice(&iflags.to_le_bytes());
        crate::receiver::SumHead::new(0, 0, 0, 0)
            .write(&mut wire)
            .expect("sum_head encodes");
        wire
    }

    /// [`echo_bytes_with_iflags`] carrying `ITEM_TRANSFER`, the common case.
    fn echo_bytes(ndx: i32) -> Vec<u8> {
        echo_bytes_with_iflags(ndx, SenderAttrs::ITEM_TRANSFER)
    }

    /// Drives `read_response_header` over `wire` with `expected_ndx` outstanding.
    fn read_header_for(
        receiver: &mut crate::receiver::ReceiverContext,
        wire: Vec<u8>,
        expected_ndx: i32,
    ) -> io::Result<ResponseHeader> {
        let pending = crate::pipeline::PendingTransfer::new_full_transfer(
            expected_ndx,
            std::path::PathBuf::from("data.txt"),
            0,
        );
        read_header_with(receiver, wire, pending, &iflags_request_config())
    }

    /// [`read_header_for`] with a caller-chosen request and receiver config.
    fn read_header_with(
        receiver: &mut crate::receiver::ReceiverContext,
        wire: Vec<u8>,
        pending: crate::pipeline::PendingTransfer,
        config: &RequestConfig,
    ) -> io::Result<ResponseHeader> {
        use protocol::codec::MonotonicNdxWriter;
        let ctx = ResponseContext {
            config,
            #[cfg(unix)]
            sandbox: None,
            #[cfg(unix)]
            dest_dir: None,
            wire_basis: wire_basis::WireBasis {
                entry_relative_path: std::path::Path::new(""),
                basis_dirs: &[],
                fuzzy_level: 0,
            },
        };
        let mut reader = crate::reader::ServerReader::new_plain(std::io::Cursor::new(wire));
        let mut ndx_codec = MonotonicNdxWriter::new(31);
        match read_response_header(&mut reader, &mut ndx_codec, pending, &ctx, receiver)? {
            HeaderOutcome::Header(header) => Ok(header),
            HeaderOutcome::Declined { ndx, .. } => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sender declined NDX {ndx}"),
            )),
            HeaderOutcome::PhaseEnd => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sender ended the phase",
            )),
        }
    }

    /// A sender that names a CLEARED file-list slot is refused with upstream's
    /// wording, even though the echo arrives in the expected order.
    ///
    /// WHY: a peer that sent a duplicate name had one of the two slots
    /// `clear_file()`d by `flist_sort_and_clean()`. The slot stays indexable, so
    /// the index resolves, but the entry has no name - upstream refuses rather
    /// than dereferencing it. Keeping `echoed_ndx == expected_ndx` here is the
    /// point: it isolates the new guard from the pre-existing ordering check, so
    /// a pass cannot be produced by the wrong error.
    ///
    /// The frame deliberately carries NO `ITEM_TRANSFER`: a cleared slot's
    /// zeroed mode is not `S_ISREG`, so an ITEM_TRANSFER frame naming it is
    /// refused earlier, by `read_ndx_and_attrs()`'s non-regular guard
    /// (`rsync.c:436-444`) - exactly as upstream, where that guard runs before
    /// `recv_files()` ever tests `F_IS_ACTIVE`. The cleared-entry diagnostic
    /// therefore owns the non-transfer frames.
    ///
    /// upstream: receiver.c:887-897 - `recv_files()` `!F_IS_ACTIVE(file)`.
    #[test]
    fn cleared_file_index_is_refused_with_upstream_wording() {
        let mut receiver = receiver_with_file_list(&["a.txt", "dup.txt"], Some(1));
        let Err(err) = read_header_for(&mut receiver, echo_bytes_with_iflags(1, 0), 1) else {
            panic!("a cleared slot must be refused");
        };
        assert!(
            err.to_string()
                .contains("refusing transfer of cleared file index 1"),
            "unexpected diagnostic: {err}"
        );
    }

    /// An ITEM_TRANSFER frame naming the same cleared slot is refused by the
    /// EARLIER guard, with the non-regular diagnostic.
    ///
    /// upstream ordering: `read_ndx_and_attrs()`'s `rsync.c:436-444` guard runs
    /// inside the attrs read, before `recv_files()`'s `F_IS_ACTIVE` test - and a
    /// cleared slot's zeroed mode fails `S_ISREG`. Pinning the ordering keeps
    /// the two refusals from swapping owners.
    #[test]
    fn cleared_slot_under_item_transfer_reports_the_non_regular_guard() {
        let mut receiver = receiver_with_file_list(&["a.txt", "dup.txt"], Some(1));
        let Err(err) = read_header_for(&mut receiver, echo_bytes(1), 1) else {
            panic!("a cleared slot under ITEM_TRANSFER must be refused");
        };
        let text = err.to_string();
        assert!(
            text.contains("received request to transfer non-regular file: 1"),
            "unexpected diagnostic: {text}"
        );
        assert!(
            !text.contains("cleared file index"),
            "the earlier guard owns the ITEM_TRANSFER frame: {text}"
        );
    }

    /// A sender that echoes ITEM_TRANSFER for an entry whose mode is not
    /// `S_IFREG` is refused with upstream's diagnostic, even though the echo
    /// arrives in the expected order.
    ///
    /// upstream: rsync.c:436-444 - `read_ndx_and_attrs()` refuses
    /// `!S_ISREG(cur_flist->files[i]->mode)` under `ITEM_TRANSFER` with
    /// `received request to transfer non-regular file: %d [%s]` and
    /// `exit_cleanup(RERR_PROTOCOL)`, on the receiving end of the echo as much
    /// as on the sender's request read. Keeping `echoed_ndx == expected_ndx`
    /// isolates the guard from the pre-existing ordering check, so a pass
    /// cannot be produced by the wrong error.
    #[test]
    fn non_regular_transfer_echo_is_refused_with_upstream_wording() {
        use protocol::flist::FileEntry;
        let mut receiver = receiver_with_entries(vec![
            FileEntry::new_file(std::path::PathBuf::from("a.txt"), 0, 0o100644),
            FileEntry::new_symlink(
                std::path::PathBuf::from("link"),
                0o777,
                std::path::PathBuf::from("a.txt"),
            ),
        ]);
        let Err(err) = read_header_for(&mut receiver, echo_bytes(1), 1) else {
            panic!("a non-regular ITEM_TRANSFER echo must be refused");
        };
        let text = err.to_string();
        assert_eq!(
            text, "received request to transfer non-regular file: 1 [receiver]",
            "the who_am_i() tag must name the receiver"
        );
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "the refusal must map to RERR_PROTOCOL"
        );
    }

    /// NON-VACUITY COMPANION: the same echo for a REGULAR entry passes the
    /// non-regular guard and yields a parsed response header.
    #[test]
    fn regular_file_echo_passes_the_non_regular_guard() {
        let mut receiver = receiver_with_file_list(&["a.txt", "b.txt"], None);
        read_header_for(&mut receiver, echo_bytes(0), 0)
            .expect("a regular-file echo must not trip the non-regular guard");
    }

    /// NON-VACUITY COMPANION: a LIVE entry echoed out of order still produces the
    /// ordering error, not the cleared-entry one.
    ///
    /// Without this, the guard could be written to reject every mismatched echo
    /// and the test above would still pass - the fixture alone would not prove
    /// that "cleared" is what is being detected.
    #[test]
    fn live_entry_echoed_out_of_order_still_reports_the_ordering_violation() {
        let mut receiver = receiver_with_file_list(&["a.txt", "b.txt"], None);
        let Err(err) = read_header_for(&mut receiver, echo_bytes(1), 0) else {
            panic!("an out-of-order echo must be refused");
        };
        let text = err.to_string();
        assert!(
            text.contains("sender echoed NDX 1 but expected 0"),
            "unexpected diagnostic: {text}"
        );
        assert!(
            !text.contains("cleared file index"),
            "the ordering fault must not be reported as a cleared entry: {text}"
        );
    }

    /// One echo naming the partial-dir file as the basis: NDX, iflags
    /// `ITEM_TRANSFER | ITEM_BASIS_TYPE_FOLLOWS`, `FNAMECMP_PARTIAL_DIR`, and
    /// an all-zero `sum_head`.
    fn partial_dir_echo(ndx: i32) -> Vec<u8> {
        use protocol::codec::{MonotonicNdxWriter, NdxCodec};
        let mut wire = Vec::new();
        MonotonicNdxWriter::new(31)
            .write_ndx(&mut wire, ndx)
            .expect("ndx encodes");
        wire.extend_from_slice(&0x8800u16.to_le_bytes());
        wire.push(0x81);
        crate::receiver::SumHead::new(0, 0, 0, 0)
            .write(&mut wire)
            .expect("sum_head encodes");
        wire
    }

    fn partial_dir_config(partial_dir: Option<&str>) -> RequestConfig {
        RequestConfig {
            partial_dir: partial_dir.map(std::path::PathBuf::from),
            ..iflags_request_config()
        }
    }

    /// The sender's `FNAMECMP_PARTIAL_DIR` selector names `partialptr` as the
    /// basis, whatever the receiver's own lookup chose.
    ///
    /// WHY: the sender built its delta against the file its selector names. A
    /// receiver that keeps its local choice applies that delta to a different
    /// file, and with in-place partial updates it would also rewrite the wrong
    /// file.
    ///
    /// upstream: receiver.c:1012, :1019-1020
    #[test]
    fn partial_dir_selector_names_partialptr_over_the_local_choice() {
        let mut receiver = receiver_with_file_list(&["data.txt"], None);
        let pending = crate::pipeline::PendingTransfer::new_whole_file_against(
            0,
            std::path::PathBuf::from("dir/data.txt"),
            std::path::PathBuf::from("alt/data.txt"),
            0,
        );
        let header = read_header_with(
            &mut receiver,
            partial_dir_echo(0),
            pending,
            &partial_dir_config(Some(".~tmp~")),
        )
        .expect("header reads");
        assert!(header.partial_dir_basis);
        assert_eq!(
            header.basis_path.as_deref(),
            Some(std::path::Path::new("dir/.~tmp~/data.txt"))
        );
    }

    /// Without a partial dir upstream's `partialptr` is the destination itself.
    ///
    /// upstream: receiver.c:1012 - `partial_dir ? partial_dir_fname(fname) : fname`
    #[test]
    fn partial_dir_selector_without_a_partial_dir_names_the_destination() {
        let mut receiver = receiver_with_file_list(&["data.txt"], None);
        let pending = crate::pipeline::PendingTransfer::new_whole_file_against(
            0,
            std::path::PathBuf::from("dir/data.txt"),
            std::path::PathBuf::from("alt/data.txt"),
            0,
        );
        let header = read_header_with(
            &mut receiver,
            partial_dir_echo(0),
            pending,
            &partial_dir_config(None),
        )
        .expect("header reads");
        assert_eq!(
            header.basis_path.as_deref(),
            Some(std::path::Path::new("dir/data.txt"))
        );
        assert!(!header.one_inplace);
    }

    /// A daemon that negotiated in-place partial updates exits with
    /// `RERR_PROTOCOL` and upstream's line when the partial basis does not
    /// open.
    ///
    /// WHY: the peer claimed a partial-dir basis the confined open refused. A
    /// daemon must not fall back silently - the in-place partial redirect is
    /// the unsafe peer option upstream rejects.
    ///
    /// upstream: receiver.c:1116-1119
    #[test]
    fn daemon_with_inplace_partial_refuses_an_unopened_partial_basis() {
        let config = RequestConfig {
            am_daemon: true,
            inplace_partial: true,
            ..partial_dir_config(Some(".~tmp~"))
        };
        let err = unopened_partial_basis_fallback(
            &config,
            std::path::Path::new("/mod/dir/data.txt"),
            std::path::Path::new("dir/data.txt"),
        )
        .expect_err("a daemon with in-place partial updates refuses");
        let violation = err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<protocol::ProtocolViolation>())
            .expect("tagged RERR_PROTOCOL");
        assert_eq!(
            violation.cause_line(),
            Some("rsync: refusing unconfined partial basis for dir/data.txt")
        );
    }

    /// Every other receiver falls back to the destination name with no basis:
    /// a pull client, and a daemon without in-place partial updates.
    ///
    /// upstream: receiver.c:1122-1123 - `fnamecmp = fname`, `fd1` stays -1
    #[test]
    fn other_receivers_fall_back_to_the_destination_name() {
        let dest = std::path::Path::new("/dst/dir/data.txt");
        for (am_daemon, inplace_partial) in [(false, true), (true, false), (false, false)] {
            let config = RequestConfig {
                inplace_partial,
                am_daemon,
                ..partial_dir_config(Some(".~tmp~"))
            };
            let fallback = unopened_partial_basis_fallback(
                &config,
                dest,
                std::path::Path::new("dir/data.txt"),
            )
            .expect("no refusal");
            assert_eq!(
                fallback, dest,
                "am_daemon={am_daemon} inplace_partial={inplace_partial}"
            );
        }
    }

    #[cfg(unix)]
    fn basis_ctx<'a>(
        config: &'a RequestConfig,
        sandbox: &'a std::sync::Arc<fast_io::DirSandbox>,
        dest_dir: &'a std::path::Path,
    ) -> ResponseContext<'a> {
        ResponseContext {
            config,
            sandbox: Some(sandbox),
            dest_dir: Some(dest_dir),
            wire_basis: wire_basis::WireBasis {
                entry_relative_path: std::path::Path::new(""),
                basis_dirs: &[],
                fuzzy_level: 0,
            },
        }
    }

    /// upstream: receiver.c:1086-1093 - the receiver opens the delta basis
    /// through the held parent descriptor, so a parent swapped for a symlink
    /// after the generator signed it cannot redirect the read outside.
    #[cfg(unix)]
    #[test]
    fn receiver_basis_under_a_swapped_parent_is_not_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(dest.join("a")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("f"), b"bait").unwrap();
        let sandbox = std::sync::Arc::new(fast_io::DirSandbox::open_root(&dest).unwrap());
        std::fs::remove_dir(dest.join("a")).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("a")).unwrap();
        let config = iflags_request_config();
        let ctx = basis_ctx(&config, &sandbox, &dest);
        assert!(
            ctx.open_basis_map(&dest.join("a/f")).is_err(),
            "the receiver read a basis through the swapped parent"
        );
    }

    /// The `--read-batch` replay opens its own basis. Before, it opened the
    /// destination basis by path, so a parent that is a symlink out of the
    /// destination supplied a file from outside it. Beneath the sandbox the
    /// walk refuses it and the entry has no basis, as in upstream's
    /// receive_data() with `fd1 == -1` (receiver.c:1080-1108, :1158-1160).
    #[cfg(unix)]
    #[test]
    fn replay_basis_under_an_escaping_parent_is_no_basis() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(dest.join("in")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("f"), b"bait").unwrap();
        std::fs::write(dest.join("in/f"), b"basis").unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("a")).unwrap();
        let sandbox = fast_io::DirSandbox::open_root(&dest).unwrap();

        assert!(
            open_usable_basis(Some(&sandbox), &dest, &dest.join("a/f")).is_none(),
            "the replay read a basis through a parent symlinked out of the destination"
        );
        let mut basis = open_usable_basis(Some(&sandbox), &dest, &dest.join("in/f"))
            .expect("an in-tree basis opens");
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut basis, &mut contents).unwrap();
        assert_eq!(contents, b"basis");
    }

    /// upstream: receiver.c:1110-1122, :1158-1160 - a basis the confined open
    /// refuses leaves the file to be received with no basis (`fd1 == -1`);
    /// it is not a fatal I/O error.
    #[cfg(unix)]
    #[test]
    fn refused_delta_basis_means_no_basis() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(dest.join("a")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("f"), b"bait").unwrap();
        std::fs::write(dest.join("a/f"), b"basis").unwrap();
        let sandbox = std::sync::Arc::new(fast_io::DirSandbox::open_root(&dest).unwrap());
        let config = iflags_request_config();
        let ctx = basis_ctx(&config, &sandbox, &dest);
        assert!(
            ctx.open_delta_basis(&dest.join("f"), &dest.join("a/f"))
                .is_some()
        );
        std::fs::remove_file(dest.join("a/f")).unwrap();
        std::fs::remove_dir(dest.join("a")).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("a")).unwrap();
        assert!(
            ctx.open_delta_basis(&dest.join("f"), &dest.join("a/f"))
                .is_none(),
            "a refused basis must leave the file without one"
        );
    }

    /// Non-vacuity: a nested in-tree basis opens and reads its own bytes.
    #[cfg(unix)]
    #[test]
    fn receiver_basis_in_a_nested_directory_opens_beneath_the_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(dest.join("a")).unwrap();
        std::fs::write(dest.join("a/f"), b"basis").unwrap();
        let sandbox = std::sync::Arc::new(fast_io::DirSandbox::open_root(&dest).unwrap());
        let config = iflags_request_config();
        let ctx = basis_ctx(&config, &sandbox, &dest);
        let mut map = ctx.open_basis_map(&dest.join("a/f")).unwrap();
        assert_eq!(map.file_size(), 5);
        assert_eq!(map.map_ptr(0, 5).unwrap(), b"basis");
    }
}
