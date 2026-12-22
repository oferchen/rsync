//! Delta application logic for file transfer.
//!
//! Contains the `DeltaApplicator` that applies delta data received from a sender
//! to reconstruct files. Mirrors upstream rsync's `receive_data()` function from
//! `receiver.c:474`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use engine::signature::FileSignature;
use logging::debug_log;

use super::checksum::ChecksumVerifier;
use super::sparse::SparseWriteState;
#[cfg(unix)]
use crate::map_file::AdaptiveMapStrategy;
#[cfg(not(unix))]
use crate::map_file::BufferedMap;
use crate::map_file::MapFile;
use crate::token_buffer::TokenBuffer;
use crate::token_reader::{DeltaToken, LiteralData, TokenReader};
use engine::BlockTouchTracker;

/// Same-fs detection cache for the `copy_file_range` fast path.
///
/// Resolved lazily on the first COPY token (so we don't pay a `metadata()`
/// syscall when the receiver never produces a COPY large enough to dispatch)
/// and cached for the remainder of the file - both fds are stable for the
/// lifetime of `DeltaApplicator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SameFsCache {
    Unresolved,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    SameFs,
    DifferentFs,
}

/// Per-applicator gate for the `FICLONERANGE` partial-clone path.
///
/// The first eligible COPY token attempts a clone; subsequent calls only
/// retry while the filesystem is still believed to support reflinks. Once a
/// clone returns `Ok(false)` we mark the path `Declined` and stop issuing
/// further ioctls so the receiver does not pay one ENOTSUP per COPY token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReflinkRangeCache {
    /// No FICLONERANGE attempt has been made yet.
    Unresolved,
    /// At least one clone succeeded - keep trying eligible ranges.
    Supported,
    /// First attempt returned `Ok(false)` (filesystem rejected the clone,
    /// alignment mismatch, or non-Linux platform). Skip further attempts.
    Declined,
}

/// Minimum filesystem block size assumed for `FICLONERANGE` alignment checks.
///
/// Btrfs, XFS, and bcachefs all use a 4 KiB block size in default
/// configurations. Configurations with larger blocks (16 KiB / 64 KiB) will
/// still attempt the clone; on alignment mismatch the kernel returns
/// `EINVAL`, the wrapper translates to `Ok(false)`, and the cache marks the
/// path `Declined` for the rest of the file. The 4 KiB floor is the
/// conservative cut-off: any range aligned to a smaller boundary cannot
/// satisfy any real-world CoW filesystem.
const REFLINK_BLOCK_ALIGNMENT: u64 = 4096;

/// Basis-file mapping strategy: adaptive (mmap above 1 MiB) on Unix,
/// buffered sliding window elsewhere.
#[cfg(unix)]
type BasisMapStrategy = AdaptiveMapStrategy;
#[cfg(not(unix))]
type BasisMapStrategy = BufferedMap;

/// Kind of writer paired with the [`DeltaApplicator`].
///
/// The basis file is always opened via [`crate::map_file::BufferedMap`] (a
/// sliding-window `read(2)` reader) rather than `mmap(2)`, regardless of the
/// writer kind. Memory-mapping the basis has two failure modes this avoids:
///
/// 1. A concurrent truncation of the basis file raises `SIGBUS` while the
///    kernel is dereferencing the now-unmapped page on our behalf - recovery
///    from in-kernel `SIGBUS` is not signal-safe. A windowed `read(2)` past
///    the shrunk EOF instead returns short and surfaces as an `io::Error`.
/// 2. When paired with an io_uring writer, cold-page faults on an mmap-backed
///    pointer submitted in an SQE are serviced under the SQE submission thread
///    (or the SQPOLL kernel thread), turning a "free" zero-copy write into a
///    synchronous fault and stalling other in-flight SQEs on the same poller.
///
/// Upstream rsync deliberately avoids `mmap(2)` for basis files for the same
/// truncation reason - see `fileio.c:316-319` + `map_ptr()` in upstream rsync.
///
/// See `docs/design/basis-file-io-policy.md` and audit
/// `docs/audits/mmap-iouring-co-usage.md` finding F1. The variant is retained
/// for callers and future policy (e.g. a SIGBUS-guarded mmap fast path) but no
/// longer changes the basis read strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BasisWriterKind {
    /// Standard buffered writer (or any writer not backed by io_uring).
    #[default]
    Standard,
    /// io_uring-backed writer (e.g. `IoUringWriter` or `IoUringDiskBatch`).
    IoUring,
}

impl BasisWriterKind {
    /// Returns true if this writer is io_uring-backed.
    #[must_use]
    pub const fn is_io_uring(self) -> bool {
        matches!(self, Self::IoUring)
    }
}

/// Configuration for delta application.
#[derive(Debug, Clone, Default)]
pub struct DeltaApplyConfig {
    /// Enable sparse file optimization.
    pub sparse: bool,
    /// Writer kind paired with this applicator.
    ///
    /// Defaults to [`BasisWriterKind::Standard`]. Set to
    /// [`BasisWriterKind::IoUring`] when the destination writer is an
    /// io_uring-backed writer (e.g. `IoUringWriter` /
    /// `IoUringDiskBatch`); the applicator then opens the basis file
    /// via `BufferedMap` to avoid handing `mmap`-backed pointers to the
    /// ring. See [`BasisWriterKind`] for the rationale.
    pub writer_kind: BasisWriterKind,
    /// Copy-on-write policy for the `FICLONERANGE` partial-reflink fast path.
    ///
    /// Defaults to [`fast_io::CowPolicy::Auto`]. When set to
    /// [`fast_io::CowPolicy::Disabled`] (the `--no-cow` flag) the applicator
    /// skips `FICLONERANGE` entirely and falls through to `copy_file_range(2)`
    /// or the read+write path, producing byte-identical output without
    /// sharing extents.
    pub cow_policy: fast_io::CowPolicy,
}

/// Result of applying a delta to a file.
#[derive(Debug, Clone, Default)]
pub struct DeltaApplyResult {
    /// Total bytes written to the output file.
    pub bytes_written: u64,
    /// Number of literal bytes received.
    pub literal_bytes: u64,
    /// Number of bytes copied from basis file.
    pub matched_bytes: u64,
    /// Number of literal tokens processed.
    pub literal_tokens: u64,
    /// Number of block reference tokens processed.
    pub block_tokens: u64,
    /// Distinct 4 KiB logical blocks written, excluding blocks upstream would
    /// seek past when updating the basis in place.
    /// upstream: fileio.c:218-243 `track_block_touches()`.
    pub touched_blocks_4k: u64,
    /// Final output position after [`DeltaApplicator::finish`].
    ///
    /// When sparse mode is active this is the position returned by
    /// [`SparseWriteState::finish`] (the materialized file length including
    /// the trailing seek+1-byte hole terminator). When sparse mode is off it
    /// is `None`; the byte count is already tracked by `bytes_written`.
    ///
    /// The receiver's post-finish size check (`receiver/transfer/sync.rs`)
    /// compares this position against the file-list entry size.
    pub final_pos: Option<u64>,
}

/// A file whose reconstructed whole-file checksum disagrees with the
/// sender's, carried as the source of the `io::Error` that
/// [`DeltaApplicator::finish`] returns.
///
/// The tokens and the file sum have been consumed, so the stream is
/// positioned at the next record and the caller can discard the update and
/// go on, as upstream's `recv_files()` does (`receiver.c:1342-1376`). The
/// counts still feed `--stats`: upstream tallies literal and matched data as
/// `receive_data()` reads them, before the verdict.
#[derive(Debug)]
pub struct VerificationFailure {
    message: String,
    /// The counts accumulated while the delta was applied.
    pub result: DeltaApplyResult,
}

impl std::fmt::Display for VerificationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for VerificationFailure {}

/// A block-match token arrived while no basis file is mapped.
///
/// The applicator does not know which file it is writing, so the caller that
/// does renders upstream's line through
/// `transfer_ops::block_match_without_basis`, exactly as the network receiver
/// does.
///
/// upstream: receiver.c:616-620 receive_data() - `got a block match with no
/// basis file for %s [%s]`, then `exit_cleanup(RERR_PROTOCOL)`.
#[derive(Debug)]
pub struct BlockMatchWithoutBasis;

impl BlockMatchWithoutBasis {
    fn error() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, Self)
    }

    /// Whether `error` is this refusal.
    #[must_use]
    pub fn is(error: &io::Error) -> bool {
        error.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<Self>,
        )
    }
}

impl std::fmt::Display for BlockMatchWithoutBasis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("got a block match with no basis file")
    }
}

impl std::error::Error for BlockMatchWithoutBasis {}

/// Applies delta data to reconstruct a file.
///
/// Mirrors upstream's `receive_data()` function structure.
///
/// # Performance Optimizations
///
/// - Uses `MapFile` for basis file access via a 256KB sliding-window
///   `read(2)` reader (`BufferedMap`) on every platform and for every
///   [`BasisWriterKind`]. The basis is never memory-mapped: a concurrent
///   truncation by another process would raise `SIGBUS` when the kernel
///   faults the unmapped tail on our behalf, whereas a windowed `read(2)`
///   past the shrunk EOF returns short and surfaces as an ordinary
///   `io::Error`. Windowed reads also keep mmap-backed pointers out of any
///   io_uring SQE, whose cold-page faults would stall the SQPOLL kernel
///   thread. Mirrors upstream rsync's deliberate use of `read(2)` for basis
///   files (`fileio.c:316-319` + `map_ptr()`). See
///   `docs/design/basis-file-io-policy.md`.
/// - Uses `TokenBuffer` for literal data, reusing the same allocation across
///   all tokens to avoid per-token heap allocations.
pub struct DeltaApplicator<'a> {
    output: File,
    sparse_state: Option<SparseWriteState>,
    checksum_verifier: ChecksumVerifier,
    basis_signature: Option<&'a FileSignature>,
    /// Cached basis file mapper, opened once and reused for all block
    /// references. Strategy resolved per [`BasisWriterKind`] and target OS.
    basis_map: Option<MapFile<BasisMapStrategy>>,
    /// Reusable buffer for literal token data to avoid per-token allocations.
    token_buffer: TokenBuffer,
    /// Cached same-filesystem decision for the `copy_file_range`
    /// fast path. Resolved on first eligible COPY token, then reused.
    same_fs: SameFsCache,
    /// Cached gate for the `FICLONERANGE` partial-clone fast path.
    /// Marks the filesystem as `Declined` after the first `Ok(false)` so the
    /// receiver does not pay one `ENOTSUP` ioctl per COPY token on
    /// non-reflink filesystems.
    reflink_range: ReflinkRangeCache,
    /// Copy-on-write policy. When `Disabled`, the `FICLONERANGE` partial
    /// clone path is skipped entirely (mirrors the `--no-cow` flag).
    cow_policy: fast_io::CowPolicy,
    /// Upstream's `updating_basis_or_equiv`: the basis is the destination being
    /// rewritten in place, so a matched block landing at its own offset is
    /// seeked past rather than written and credits no touched blocks.
    /// upstream: receiver.c:640-645, fileio.c:294-313 skip_matched().
    updating_basis: bool,
    /// Dense-mode touched blocks; sparse mode credits its own data spans.
    touched: BlockTouchTracker,
    /// Output offset the reconstruction starts at: the kept prefix under
    /// `--append`, otherwise 0.
    start_offset: u64,
    stats: DeltaApplyResult,
}

impl<'a> DeltaApplicator<'a> {
    /// Creates a new delta applicator.
    ///
    /// If `basis_path` is provided, opens the file once and caches it for
    /// efficient block reference lookups. The basis is always read through a
    /// 256KB sliding-window `read(2)` reader (`BufferedMap`), never memory
    /// mapped, so a concurrent truncation of the basis by another process
    /// surfaces as an ordinary short-read `io::Error` instead of a `SIGBUS`
    /// the kernel raises while faulting an unmapped page on our behalf. This
    /// also keeps mmap-backed pointers out of any io_uring SQE. Mirrors
    /// upstream rsync's `fileio.c:316-319` rationale for using `read(2)`
    /// instead of `mmap(2)` on basis files. See
    /// `docs/design/basis-file-io-policy.md`.
    pub fn new(
        output: File,
        config: &DeltaApplyConfig,
        checksum_verifier: ChecksumVerifier,
        basis_signature: Option<&'a FileSignature>,
        basis_path: Option<&'a Path>,
    ) -> io::Result<Self> {
        let basis_map = if let Some(path) = basis_path {
            // Always read the basis through the windowed read() reader, never
            // mmap. If another process truncates the basis mid-transfer (the
            // canonical case upstream cites: a mailer rewriting the file), a
            // dereference of the now-unmapped tail raises SIGBUS while the
            // kernel is faulting the page in on our behalf - unrecoverable
            // without a signal handler. A read(2) past the shrunk EOF instead
            // returns short and surfaces as an ordinary io::Error the receiver
            // reports as a transfer failure. Buffered reads also keep
            // mmap-backed pointers out of any io_uring SQE, whose cold-page
            // faults would otherwise stall the SQPOLL kernel thread.
            // upstream: fileio.c:316-319 comment + map_ptr() deliberately use
            // read(2) instead of mmap(2) on basis files for this exact reason.
            let _ = config.writer_kind;
            #[cfg(unix)]
            let map = MapFile::open_adaptive_buffered(path);
            #[cfg(not(unix))]
            let map = MapFile::<BufferedMap>::open(path);

            Some(map.map_err(|e| {
                io::Error::new(e.kind(), format!("failed to open basis file {path:?}: {e}"))
            })?)
        } else {
            None
        };
        Ok(Self::with_basis_map(
            output,
            config,
            checksum_verifier,
            basis_signature,
            basis_map,
        ))
    }

    /// Creates a delta applicator over a basis the caller already opened, or
    /// none. The receiver opens a basis inside the destination beneath its
    /// sandbox, so the applicator must not reopen it by path.
    ///
    /// upstream: receiver.c:1080-1108 opens `fnamecmp` (via `held_dfd_for()` +
    /// `do_open_atfd()` or `secure_relative_open()`) and hands `fd1` to
    /// `receive_data()`; receiver.c:1158-1160 runs with no basis when it is -1.
    ///
    /// # Errors
    ///
    /// Returns an error if the basis size cannot be determined.
    pub fn with_basis_file(
        output: File,
        config: &DeltaApplyConfig,
        checksum_verifier: ChecksumVerifier,
        basis_signature: Option<&'a FileSignature>,
        basis: Option<File>,
    ) -> io::Result<Self> {
        #[cfg(unix)]
        let basis_map = basis
            .map(MapFile::from_file_adaptive_buffered)
            .transpose()?;
        #[cfg(not(unix))]
        let basis_map = basis.map(MapFile::from_file).transpose()?;
        Ok(Self::with_basis_map(
            output,
            config,
            checksum_verifier,
            basis_signature,
            basis_map,
        ))
    }

    fn with_basis_map(
        output: File,
        config: &DeltaApplyConfig,
        checksum_verifier: ChecksumVerifier,
        basis_signature: Option<&'a FileSignature>,
        basis_map: Option<MapFile<BasisMapStrategy>>,
    ) -> Self {
        Self {
            output,
            sparse_state: config.sparse.then(SparseWriteState::new),
            checksum_verifier,
            basis_signature,
            basis_map,
            token_buffer: TokenBuffer::with_default_capacity(),
            same_fs: SameFsCache::Unresolved,
            reflink_range: ReflinkRangeCache::Unresolved,
            cow_policy: config.cow_policy,
            updating_basis: false,
            touched: BlockTouchTracker::new(),
            start_offset: 0,
            stats: DeltaApplyResult::default(),
        }
    }

    /// Marks this applicator as updating its basis in place (upstream's
    /// `updating_basis_or_equiv`), so matched blocks at their own offset are
    /// not credited as touched blocks.
    ///
    /// upstream: receiver.c:640-645 - `if (updating_basis_or_equiv) { if
    /// (offset == offset2 && fd != -1) { skip_matched(...); continue; } }`
    #[must_use]
    pub const fn with_updating_basis(mut self, updating_basis: bool) -> Self {
        self.updating_basis = updating_basis;
        self
    }

    /// Starts the reconstruction at `offset` in the output, keeping the
    /// `[0, offset)` prefix already there (`--append`). With `verify_prefix`
    /// (`--append-verify`) that prefix is read from the basis into the
    /// whole-file checksum first, so a prefix that differs from the sender's
    /// fails verification.
    ///
    /// upstream: receiver.c:524-545 receive_data() - `sum.flength` prefix,
    /// `sum_update()` over it in `CHUNK_SIZE` steps when `append_mode == 2 &&
    /// mapbuf`, then `offset = sum.flength` and `lseek(fd, offset)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the prefix cannot be read or the seek fails.
    pub fn starting_at(mut self, offset: u64, verify_prefix: bool) -> io::Result<Self> {
        if verify_prefix && let Some(basis_map) = self.basis_map.as_mut() {
            let mut pos = 0;
            while pos < offset {
                let len = (offset - pos).min(crate::constants::CHUNK_SIZE as u64) as usize;
                self.checksum_verifier.update(basis_map.map_ptr(pos, len)?);
                pos += len as u64;
            }
        }
        self.output.seek(SeekFrom::Start(offset))?;
        self.start_offset = offset;
        Ok(self)
    }

    /// Current output offset: the start offset plus the bytes reconstructed.
    const fn output_offset(&self) -> u64 {
        self.start_offset + self.stats.bytes_written
    }

    /// Returns true if a basis file is open and is using the mmap strategy.
    ///
    /// Used by tests to verify the policy decision in [`Self::new`]: the basis
    /// is always opened through the windowed `BufferedMap` reader, so this must
    /// return `false` for every writer kind and file size. See
    /// `docs/design/basis-file-io-policy.md`.
    #[must_use]
    pub fn basis_uses_mmap(&self) -> bool {
        #[cfg(unix)]
        {
            self.basis_map.as_ref().is_some_and(MapFile::is_mmap)
        }
        #[cfg(not(unix))]
        {
            // BufferedMap is the only basis strategy on non-Unix.
            false
        }
    }

    /// Returns true if a basis file is open. Used by tests.
    #[must_use]
    pub fn has_basis(&self) -> bool {
        self.basis_map.is_some()
    }

    /// Applies literal data.
    pub fn apply_literal(&mut self, data: &[u8]) -> io::Result<()> {
        debug_log!(
            Deltasum,
            3,
            "recv literal data len={} offset={}",
            data.len(),
            self.output_offset()
        );

        self.checksum_verifier.update(data);

        if let Some(ref mut sparse) = self.sparse_state {
            sparse.write(&mut self.output, data)?;
        } else {
            self.output.write_all(data)?;
            self.touched.record(self.output_offset(), data.len() as u64);
        }

        self.stats.bytes_written += data.len() as u64;
        self.stats.literal_bytes += data.len() as u64;
        self.stats.literal_tokens += 1;
        Ok(())
    }

    /// Applies a block reference by copying from basis file.
    ///
    /// Uses the cached `MapFile` opened in [`Self::new`], which always reads
    /// the basis through a 256KB sliding-window `read(2)` reader
    /// (`BufferedMap`) on every platform. The basis is never memory-mapped so
    /// a concurrent truncation cannot raise `SIGBUS`, and no mmap pointer can
    /// reach an io_uring SQE (audit `docs/audits/mmap-iouring-co-usage.md`
    /// finding F1; upstream `fileio.c:316-319` + `map_ptr()`).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The block index is out of bounds (>= block count), checked first as
    ///   upstream does (`receiver.c:585-589`)
    /// - No basis file is available
    pub fn apply_block_ref(&mut self, block_idx: usize) -> io::Result<()> {
        let (offset, bytes_to_copy) =
            super::block_span(self.basis_signature.map(FileSignature::layout), block_idx)?;
        let out_offset = self.output_offset();
        let Some(basis_map) = self.basis_map.as_mut() else {
            return Err(BlockMatchWithoutBasis::error());
        };
        // upstream: receiver.c:640-645 - an in-place update seeks past a block
        // already at its own offset, so it credits no touched blocks.
        let seek_matched = self.updating_basis && offset == out_offset;

        debug_log!(
            Deltasum,
            3,
            "recv block ref idx={} basis_offset={} len={} output_offset={}",
            block_idx,
            offset,
            bytes_to_copy,
            out_offset
        );

        // Fast path: when no checksum is being accumulated (CSUM_NONE)
        // and no sparse rewrite is in flight, hand the basis-to-dest copy off
        // to `copy_file_range(2)` instead of bouncing bytes through userspace.
        // Deviation from upstream: 3.5.1 never uses copy_file_range; this
        // oc-only optimization produces byte-identical output.
        if Self::should_try_kernel_copy(
            &self.checksum_verifier,
            self.sparse_state.as_ref(),
            bytes_to_copy,
        ) && let Some(basis_file) = basis_map.buffered_basis_file()
        {
            let dest_off = out_offset;

            // Try FICLONERANGE first when the basis and
            // destination ranges are block-aligned and large enough to
            // amortize the ioctl. Success is metadata-only - no bytes
            // traverse userspace or the kernel page cache. Failure
            // (`Ok(false)`) falls through to `copy_file_range(2)`.
            if Self::try_clone_basis_range(
                basis_file,
                offset,
                &self.output,
                dest_off,
                bytes_to_copy,
                self.cow_policy,
                &mut self.reflink_range,
                &mut self.same_fs,
            )? {
                self.output
                    .seek(SeekFrom::Start(dest_off + bytes_to_copy as u64))?;
                if !seek_matched {
                    self.touched.record(dest_off, bytes_to_copy as u64);
                }
                self.stats.bytes_written += bytes_to_copy as u64;
                self.stats.matched_bytes += bytes_to_copy as u64;
                self.stats.block_tokens += 1;
                return Ok(());
            }

            let dispatched = Self::try_copy_basis_range(
                basis_file,
                offset,
                &self.output,
                dest_off,
                bytes_to_copy,
                &mut self.same_fs,
            )?;
            if dispatched == bytes_to_copy {
                // Kernel honoured the full range. copy_file_range does
                // not advance the destination file position, so seek
                // forward to keep subsequent literal writes contiguous.
                self.output
                    .seek(SeekFrom::Start(dest_off + dispatched as u64))?;
                if !seek_matched {
                    self.touched.record(dest_off, dispatched as u64);
                }
                self.stats.bytes_written += dispatched as u64;
                self.stats.matched_bytes += dispatched as u64;
                self.stats.block_tokens += 1;
                return Ok(());
            }
            // Partial or zero dispatch: fall through to read+write. The
            // destination position has not been touched (no seek issued).
        }

        let block_data = basis_map.map_ptr(offset, bytes_to_copy)?;

        self.checksum_verifier.update(block_data);

        if let Some(ref mut sparse) = self.sparse_state {
            if seek_matched {
                sparse.skip_matched(&mut self.output, block_data)?;
            } else {
                sparse.write(&mut self.output, block_data)?;
            }
        } else {
            self.output.write_all(block_data)?;
            if !seek_matched {
                self.touched.record(out_offset, bytes_to_copy as u64);
            }
        }

        self.stats.bytes_written += bytes_to_copy as u64;
        self.stats.matched_bytes += bytes_to_copy as u64;
        self.stats.block_tokens += 1;
        Ok(())
    }

    /// Predicate gating the `copy_file_range` fast path.
    ///
    /// Returns `true` when in-kernel copy is safe to attempt:
    /// - the checksum verifier is `None` (no per-byte digest to maintain),
    /// - no sparse rewrite is active (sparse needs zero-run scanning),
    /// - the COPY range is at least `COPY_BASIS_RANGE_MIN_BYTES` so the
    ///   syscall overhead pays off.
    #[inline]
    fn should_try_kernel_copy(
        verifier: &ChecksumVerifier,
        sparse: Option<&SparseWriteState>,
        bytes_to_copy: usize,
    ) -> bool {
        if !verifier.is_noop() {
            return false;
        }
        if sparse.is_some() {
            return false;
        }
        bytes_to_copy >= fast_io::COPY_BASIS_RANGE_MIN_BYTES
    }

    /// Resolves same-filesystem placement (cached) and dispatches the kernel
    /// copy on the first call when the basis and destination share an `st_dev`.
    ///
    /// Returns the byte count actually written by the kernel. `Ok(0)` is the
    /// caller's signal to fall back to read+write; the wrapper guarantees the
    /// destination has not been mutated in that case.
    fn try_copy_basis_range(
        basis_file: &File,
        basis_off: u64,
        dest_file: &File,
        dest_off: u64,
        bytes_to_copy: usize,
        cache: &mut SameFsCache,
    ) -> io::Result<usize> {
        if *cache == SameFsCache::Unresolved {
            *cache = Self::resolve_same_fs(basis_file, dest_file);
        }
        if *cache == SameFsCache::DifferentFs {
            return Ok(0);
        }
        fast_io::copy_basis_range(basis_file, basis_off, dest_file, dest_off, bytes_to_copy)
    }

    /// Attempts a `FICLONERANGE` partial reflink for a COPY token.
    ///
    /// Returns `Ok(true)` when the kernel cloned the full range (metadata-only,
    /// zero data transferred), `Ok(false)` when the platform, filesystem,
    /// alignment, or per-applicator gate disqualifies the call. The
    /// destination is untouched on `Ok(false)` and the caller falls through to
    /// `copy_file_range(2)`.
    ///
    /// The gating rules are conservative:
    ///
    /// - The [`fast_io::CowPolicy`] must not be `Disabled`. `--no-cow`
    ///   suppresses every reflink attempt and falls straight through to
    ///   `copy_file_range(2)`.
    /// - The cache must not be in the `Declined` state. After one negative
    ///   result we assume the filesystem does not support reflinks and stop
    ///   retrying.
    /// - The COPY range must be at least [`fast_io::CLONE_FILE_RANGE_MIN_BYTES`]
    ///   so the metadata-transaction cost is amortized.
    /// - Both file offsets and the length must be multiples of
    ///   [`REFLINK_BLOCK_ALIGNMENT`]. `FICLONERANGE` rejects unaligned
    ///   requests with `EINVAL`; checking up-front avoids burning one ioctl
    ///   per misaligned token.
    /// - The basis and destination must share an `st_dev`. `FICLONERANGE`
    ///   only reflinks within a single filesystem and fails with `EXDEV`
    ///   across mounts; the shared [`SameFsCache`] (also consulted by the
    ///   sibling `copy_file_range` path) lets us skip the doomed ioctl after
    ///   resolving the device pair once per file.
    fn try_clone_basis_range(
        basis_file: &File,
        basis_off: u64,
        dest_file: &File,
        dest_off: u64,
        bytes_to_copy: usize,
        cow_policy: fast_io::CowPolicy,
        cache: &mut ReflinkRangeCache,
        same_fs: &mut SameFsCache,
    ) -> io::Result<bool> {
        // `--no-cow`: never attempt a reflink. Fall through to
        // copy_file_range(2); leave the cache untouched so toggling the
        // policy back on within the same applicator can still clone.
        if cow_policy == fast_io::CowPolicy::Disabled {
            return Ok(false);
        }
        if *cache == ReflinkRangeCache::Declined {
            return Ok(false);
        }
        let len = bytes_to_copy as u64;
        if len < fast_io::CLONE_FILE_RANGE_MIN_BYTES {
            return Ok(false);
        }
        if !basis_off.is_multiple_of(REFLINK_BLOCK_ALIGNMENT)
            || !dest_off.is_multiple_of(REFLINK_BLOCK_ALIGNMENT)
            || !len.is_multiple_of(REFLINK_BLOCK_ALIGNMENT)
        {
            return Ok(false);
        }
        if *same_fs == SameFsCache::Unresolved {
            *same_fs = Self::resolve_same_fs(basis_file, dest_file);
        }
        if *same_fs == SameFsCache::DifferentFs {
            return Ok(false);
        }
        let cloned =
            fast_io::try_clone_file_range(basis_file, basis_off, dest_file, dest_off, len)?;
        *cache = if cloned {
            ReflinkRangeCache::Supported
        } else {
            ReflinkRangeCache::Declined
        };
        Ok(cloned)
    }

    /// Computes the same-filesystem decision once per file.
    ///
    /// On Linux, checks `st_dev` to ensure `copy_file_range` can operate
    /// within a single filesystem (required on kernel < 5.3). On Windows,
    /// the `ReadFile`/`WriteFile` + `OVERLAPPED` path works regardless of
    /// volume, so we always return `SameFs` to enable the fast path. On
    /// other platforms the fast path is unavailable, so the result is
    /// `DifferentFs`.
    fn resolve_same_fs(basis: &File, dest: &File) -> SameFsCache {
        #[cfg(target_os = "linux")]
        {
            // Shared st_dev comparison so the delta-apply
            // FICLONERANGE gate and the whole-file FICLONE gate agree.
            match fast_io::same_fs::files_same_device(basis, dest) {
                Some(true) => SameFsCache::SameFs,
                _ => SameFsCache::DifferentFs,
            }
        }
        #[cfg(target_os = "windows")]
        {
            // The Windows copy_basis_range implementation uses
            // ReadFile/WriteFile with OVERLAPPED offsets, which works
            // cross-volume. No same-filesystem constraint.
            let _ = (basis, dest);
            SameFsCache::SameFs
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (basis, dest);
            SameFsCache::DifferentFs
        }
    }

    /// Reads and applies a single token from the wire via the shared
    /// [`TokenReader`].
    ///
    /// Returns `Ok(true)` if more tokens are expected, `Ok(false)` at the
    /// `End` marker. The `token_reader` handles BOTH the plain 4-byte-LE
    /// framing AND the compressed (`-z`) DEFLATED_DATA framing, exactly like
    /// the pipelined receiver loop in `transfer_ops/token_loop.rs`. After
    /// every block reference the basis bytes are fed back into the
    /// decompressor dictionary via [`TokenReader::see_token`] so the inflate
    /// state stays synchronized with the sender's deflate state - the critical
    /// step that plain raw-`i32` reads omit (upstream: `token.c:688`
    /// `see_deflate_token()`).
    ///
    /// Uses the applicator's reusable `TokenBuffer` for `Pending` literal
    /// reads to avoid per-token heap allocations. The pipelined path additionally
    /// attempts a zero-copy `try_borrow_exact` on its concrete `ServerReader`;
    /// that is a pure I/O optimization with byte-identical output, so the
    /// generic `R: Read` path here always reads into the buffer.
    pub fn apply_token<R: Read>(
        &mut self,
        reader: &mut R,
        token_reader: &mut TokenReader,
    ) -> io::Result<bool> {
        match token_reader.read_token(reader)? {
            DeltaToken::End => {
                debug_log!(
                    Deltasum,
                    2,
                    "recv data complete, final offset={}",
                    self.output_offset()
                );
                Ok(false)
            }
            DeltaToken::Literal(LiteralData::Ready(data)) => {
                self.apply_literal_bytes(&data)?;
                Ok(true)
            }
            DeltaToken::Literal(LiteralData::Pending(len)) => {
                self.token_buffer.resize_for(len);
                reader.read_exact(self.token_buffer.as_mut_slice())?;
                // SAFETY: split the borrow so the literal write does not alias
                // the buffer mutably; `apply_literal_bytes` only reads.
                let len = self.token_buffer.len();
                self.apply_literal_from_buffer(len)?;
                Ok(true)
            }
            DeltaToken::BlockRef(block_idx) => {
                self.apply_block_ref(block_idx)?;
                // upstream: token.c:688 see_deflate_token() - keep the inflate
                // dictionary synced with the sender after every block match.
                // Mirrors `transfer_ops/token_loop.rs`. Only the
                // compressed reader needs the bytes; for the plain reader
                // see_token is a no-op, so we avoid the extra basis map there.
                if token_reader.is_compressed() {
                    self.feed_see_token(block_idx, token_reader)?;
                }
                Ok(true)
            }
        }
    }

    /// Writes an already-materialized literal slice (the compressed-token
    /// `Ready` payload), feeding the checksum verifier and bumping counters.
    fn apply_literal_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        let len = data.len();
        debug_log!(
            Deltasum,
            3,
            "recv literal data len={} offset={}",
            len,
            self.output_offset()
        );
        self.checksum_verifier.update(data);
        if let Some(ref mut sparse) = self.sparse_state {
            sparse.write(&mut self.output, data)?;
        } else {
            self.output.write_all(data)?;
            self.touched.record(self.output_offset(), len as u64);
        }
        self.stats.bytes_written += len as u64;
        self.stats.literal_bytes += len as u64;
        self.stats.literal_tokens += 1;
        Ok(())
    }

    /// Writes the first `len` bytes of the reusable token buffer as a literal.
    ///
    /// Kept separate from [`Self::apply_literal_bytes`] so the buffer borrow
    /// does not collide with the `&mut self.output` / `&mut self.sparse_state`
    /// borrows inside the write.
    fn apply_literal_from_buffer(&mut self, len: usize) -> io::Result<()> {
        debug_log!(
            Deltasum,
            3,
            "recv literal data len={} offset={}",
            len,
            self.output_offset()
        );
        // Borrow the verifier and output disjointly from the token buffer.
        let Self {
            token_buffer,
            checksum_verifier,
            sparse_state,
            output,
            touched,
            start_offset,
            stats,
            ..
        } = self;
        let data = &token_buffer.as_slice()[..len];
        checksum_verifier.update(data);
        if let Some(sparse) = sparse_state.as_mut() {
            sparse.write(output, data)?;
        } else {
            output.write_all(data)?;
            touched.record(*start_offset + stats.bytes_written, len as u64);
        }
        stats.bytes_written += len as u64;
        stats.literal_bytes += len as u64;
        stats.literal_tokens += 1;
        Ok(())
    }

    /// Maps the basis bytes for `block_idx` and feeds them into the
    /// decompressor dictionary via [`TokenReader::see_token`].
    ///
    /// Mirrors the pipelined receiver's `token_reader.see_token(block_data)`
    /// call (`transfer_ops/token_loop.rs`). The block index has already been bounds-checked by
    /// [`Self::apply_block_ref`], so a missing basis here is an internal
    /// invariant violation surfaced as `InvalidData`.
    fn feed_see_token(
        &mut self,
        block_idx: usize,
        token_reader: &mut TokenReader,
    ) -> io::Result<()> {
        let (offset, bytes_to_copy) =
            super::block_span(self.basis_signature.map(FileSignature::layout), block_idx)?;
        let Some(basis_map) = self.basis_map.as_mut() else {
            return Err(BlockMatchWithoutBasis::error());
        };
        let block_data = basis_map.map_ptr(offset, bytes_to_copy)?;
        token_reader.see_token(block_data)
    }

    /// Finalizes delta application with checksum verification.
    ///
    /// When `expected_size` is `Some` and sparse mode is active, also verifies
    /// the materialized file length matches, mirroring the live receiver's
    /// post-finish size check (`receiver/transfer/sync.rs`). The
    /// sparse final position is recorded in
    /// [`DeltaApplyResult::final_pos`] regardless.
    ///
    /// Returns the reconstructed output [`File`] alongside the result so the
    /// caller can fsync and commit the very handle that received the data -
    /// the live receiver path requires this handle for `--fsync` before the
    /// temp-file rename.
    pub fn finish<R: Read>(
        mut self,
        reader: &mut R,
        expected_size: Option<u64>,
    ) -> io::Result<(File, DeltaApplyResult)> {
        self.stats.touched_blocks_4k = self
            .sparse_state
            .as_ref()
            .map_or(self.touched.total(), SparseWriteState::touched_blocks);
        if let Some(ref mut sparse) = self.sparse_state {
            let final_pos = sparse.finish(&mut self.output)?;
            // upstream: fileio.c:47 sparse_end() - ftruncate to the logical
            // length (leaving the trailing region a hole) and punch any
            // in-basis zero runs, instead of materializing a trailing byte.
            self.output.set_len(final_pos)?;
            for (pos, len) in sparse.take_holes() {
                fast_io::punch_hole(&mut self.output, pos, len)?;
            }
            self.stats.final_pos = Some(final_pos);
            if let Some(expected) = expected_size
                && final_pos != expected
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "sparse file size mismatch: expected {expected} bytes, \
                             got {final_pos} bytes"
                    ),
                ));
            }
        }

        // upstream: sum_end(char *sum) writes into caller-provided buffer.
        // sync_all() is not called - upstream rsync only fsyncs with --fsync.
        let expected_len = self.checksum_verifier.digest_len();
        let mut expected = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        reader.read_exact(&mut expected[..expected_len])?;
        // upstream: receiver.c:688-689 DEBUG_GTE(DELTASUM, 2)
        debug_log!(Deltasum, 2, "got file_sum");

        let mut computed = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        let computed_len = self.checksum_verifier.finalize_into(&mut computed);

        debug_log!(
            Deltasum,
            3,
            "recv checksum verify expected={:02x?} computed={:02x?}",
            &expected[..computed_len.min(4)],
            &computed[..computed_len.min(4)]
        );

        if computed[..computed_len] != expected[..expected_len] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                VerificationFailure {
                    message: format!(
                        "checksum verification failed: expected {:02x?}, got {:02x?}",
                        &expected[..expected_len],
                        &computed[..computed_len]
                    ),
                    result: self.stats,
                },
            ));
        }

        // Deviation from upstream: oc-only summary trace; `receive_data()`
        // (receiver.c:474) emits no per-file token summary.
        debug_log!(
            Deltasum,
            1,
            "recv: {} tokens ({} literal, {} block), {} bytes total ({} literal, {} matched)",
            self.stats.literal_tokens + self.stats.block_tokens,
            self.stats.literal_tokens,
            self.stats.block_tokens,
            self.stats.bytes_written,
            self.stats.literal_bytes,
            self.stats.matched_bytes
        );

        Ok((self.output, self.stats))
    }
}

/// Reads all delta tokens and applies them.
///
/// The `token_reader` selects the wire framing (plain 4-byte-LE or compressed
/// DEFLATED_DATA) and is threaded through every token so the compressed
/// inflate dictionary stays synchronized via `see_token` after each block
/// match. `receiver/transfer/sync.rs` drives each file through this function.
pub fn apply_delta_stream<R: Read>(
    reader: &mut R,
    applicator: &mut DeltaApplicator<'_>,
    token_reader: &mut TokenReader,
) -> io::Result<()> {
    // Deviation from upstream: oc-only trace; `receive_data()` (receiver.c:474)
    // logs no start marker.
    debug_log!(Deltasum, 2, "recv delta stream start");

    while applicator.apply_token(reader, token_reader)? {}
    Ok(())
}

/// The deflate window rsync compresses with (`-15` window bits, `token.c:584`):
/// a back-reference never reaches further than this.
const INFLATE_WINDOW: usize = 32 * 1024;

/// Stand-in history for matched blocks of a discarded delta.
static ZERO_HISTORY: [u8; INFLATE_WINDOW] = [0; INFLATE_WINDOW];

/// Drains a file's delta stream with no output and no basis, then consumes the
/// trailing whole-file checksum.
///
/// This is the receiver's DISCARD path: the temp file could not be created
/// (e.g. a read-only destination directory yielded `EACCES`), yet the sender
/// has already committed to streaming an ordinary delta for this file. The
/// bytes MUST be read off the wire in full or the protocol desyncs and every
/// subsequent file (and the goodbye handshake) is corrupted. Nothing is
/// written and no basis is mapped.
///
/// Token handling mirrors upstream `receive_data()` when `fd == -1` and
/// `mapbuf == NULL`:
///
/// - Literal tokens: the data bytes are read off the wire and dropped without
///   writing (`receiver.c:579` `write_file` is guarded by `fd != -1`). On the
///   compressed path the decoder returns the already-decompressed payload, so
///   reading the token keeps the inflate stream in sync.
/// - Block-match tokens: bounded by `layout`, the echoed `sum_head`, exactly as
///   on the write path (`receiver.c:585-589` runs before the `fd`/`mapbuf`
///   tests), then absorbed with NO basis read, like the
///   `if (!mapbuf) { ...; offset += len; continue; }` branch at
///   `receiver.c:616-624`.
/// - Deliberate deviation from rsync 3.5.2: each matched block's length is
///   still fed into the inflate history, from a static zero buffer. Upstream's
///   discard (`receiver.c:696-699`) passes no basis, so the `if (mapbuf)`
///   `see_token` call (`receiver.c:633-636`) never runs, and under `-z` (zlib)
///   the inflater's history no longer matches the sender's deflate history. A
///   later literal of the same file that refers back into a matched block then
///   fails with `Z_DATA_ERROR` and 3.5.2 aborts the whole transfer
///   (`token.c:664-668`, "inflate returned -3", exit 12). oc completes instead:
///   the discarded output is dropped and the inflater is reset for the next
///   file (`token.c:592`), so only the history's length matters, not its bytes,
///   and only the last `INFLATE_WINDOW` bytes of it can be referenced. This
///   is read side only; no byte on the wire changes. A pre-fix upstream
///   version dereferenced `full_fname(fname)` with `fname == NULL` here and
///   crashed the receiver on an otherwise normal transfer (the
///   "nulldereference" the upstream test guards); we simply absorb the match.
///
/// After the `End` token, the sender always writes the whole-file checksum
/// (`xfer_sum_len` bytes); upstream's `receive_data()` reads it unconditionally
/// at `receiver.c:687` regardless of `fd`. `checksum_len` MUST equal the
/// negotiated digest length ([`ChecksumVerifier::digest_len`]).
///
/// # Upstream Reference
///
/// - `receiver.c:696-699` - `discard_receive_data()` calls
///   `receive_data(f_in, NULL, -1, 0, NULL, -1, file, 0)`.
/// - `receiver.c:1254-1261` - `open_tmpfile` failure -> `discard_receive_data`
///   + `continue` (no propagation out of the receive loop).
/// - `receiver.c:616-624` - block-match-with-no-basis absorb (`offset += len`).
/// - `receiver.c:633-636` - the `see_token` call the discard skips upstream.
/// - `receiver.c:687` - trailing `read_buf(f_in, sender_file_sum, xfer_sum_len)`.
///
/// The returned tally is what the discarded delta described: upstream counts
/// `stats.literal_data` and `stats.matched_data` for it all the same
/// (`receiver.c:574`, `:596`).
pub fn discard_delta_stream<R: Read>(
    reader: &mut R,
    token_reader: &mut TokenReader,
    layout: Option<signature::SignatureLayout>,
    checksum_len: usize,
) -> io::Result<DiscardedDelta> {
    discard_delta(
        reader,
        token_reader,
        TokenReader::read_token,
        layout,
        checksum_len,
    )
}

/// [`discard_delta_stream`] for a recorded delta that a replay does not write.
///
/// A literal run may be longer than one chunk, as rsync 3.5.2 allows it
/// (`token.c:289-314` `simple_recv_token()`). A dry run needs that: it takes
/// bytes it skipped for the next row, and has to follow them as far as 3.5.2.
///
/// # Errors
///
/// As [`discard_delta_stream`], but for the refusal of a long literal run.
pub fn discard_recorded_delta<R: Read>(
    reader: &mut R,
    token_reader: &mut TokenReader,
    layout: Option<signature::SignatureLayout>,
    checksum_len: usize,
) -> io::Result<DiscardedDelta> {
    discard_delta(
        reader,
        token_reader,
        TokenReader::read_token_of_any_length,
        layout,
        checksum_len,
    )
}

fn discard_delta<R: Read>(
    reader: &mut R,
    token_reader: &mut TokenReader,
    next_token: fn(&mut TokenReader, &mut R) -> io::Result<DeltaToken>,
    layout: Option<signature::SignatureLayout>,
    checksum_len: usize,
) -> io::Result<DiscardedDelta> {
    debug_log!(Deltasum, 2, "recv delta stream discard start");

    let mut discarded = DiscardedDelta::default();
    let mut scratch = Vec::new();
    loop {
        match next_token(token_reader, reader)? {
            DeltaToken::End => break,
            // Compressed literal: decoder already consumed + decompressed the
            // wire bytes; drop the payload.
            DeltaToken::Literal(LiteralData::Ready(data)) => {
                discarded.literal_bytes += data.len() as u64;
            }
            // Plain literal: read the raw bytes off the wire and drop them.
            // upstream: receiver.c:579 write_file is skipped when fd == -1.
            DeltaToken::Literal(LiteralData::Pending(len)) => {
                // The length is the peer's; read it in pieces, as upstream's
                // simple_recv_token() (token.c) does, so that a damaged one
                // ends at the end of the stream instead of in an allocation.
                scratch.resize(crate::constants::CHUNK_SIZE, 0);
                let mut left = len;
                while left > 0 {
                    let piece = left.min(scratch.len());
                    reader.read_exact(&mut scratch[..piece])?;
                    left -= piece;
                }
                discarded.literal_bytes += len as u64;
            }
            // Block match with no basis: absorb without reading a basis
            // block (upstream: receiver.c:616-624), but keep the inflate
            // history the length the sender's deflate history has - the
            // deliberate deviation documented above.
            DeltaToken::BlockRef(index) => {
                let (_, len) = super::block_span(layout, index)?;
                token_reader.see_token(&ZERO_HISTORY[..len.min(INFLATE_WINDOW)])?;
                discarded.matched_bytes += len as u64;
            }
        }
    }

    // upstream: receiver.c:687 - the sender always trails the delta with the
    // whole-file checksum; consume it so the stream stays aligned for the next
    // NDX / goodbye. On the discard path there is nothing to verify against.
    let mut sink = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    reader.read_exact(&mut sink[..checksum_len])?;
    // upstream: receiver.c:688-689 DEBUG_GTE(DELTASUM, 2)
    debug_log!(Deltasum, 2, "got file_sum");

    debug_log!(Deltasum, 2, "recv delta stream discard complete");
    Ok(discarded)
}

/// The data a delta dropped by [`discard_delta_stream`] described.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscardedDelta {
    /// Bytes carried as literal data.
    pub literal_bytes: u64,
    /// Bytes named by block references.
    pub matched_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// The echoed head of a one-block delta: a single full 700-byte block.
    fn one_block_head() -> Option<signature::SignatureLayout> {
        Some(signature::SignatureLayout::from_raw_parts(
            std::num::NonZeroU32::new(700).expect("non-zero"),
            0,
            1,
            std::num::NonZeroU8::new(16).expect("non-zero"),
        ))
    }

    #[test]
    fn delta_apply_config_default() {
        let config = DeltaApplyConfig::default();
        assert!(!config.sparse);
        assert_eq!(config.writer_kind, BasisWriterKind::Standard);
    }

    #[test]
    fn delta_apply_result_default() {
        let result = DeltaApplyResult::default();
        assert_eq!(result.bytes_written, 0);
        assert_eq!(result.literal_bytes, 0);
        assert_eq!(result.matched_bytes, 0);
    }

    #[test]
    fn delta_apply_config_sparse_enabled() {
        let config = DeltaApplyConfig {
            sparse: true,
            writer_kind: BasisWriterKind::Standard,
            cow_policy: fast_io::CowPolicy::Auto,
        };
        assert!(config.sparse);
    }

    #[test]
    fn basis_writer_kind_io_uring_predicate() {
        assert!(BasisWriterKind::IoUring.is_io_uring());
        assert!(!BasisWriterKind::Standard.is_io_uring());
        assert_eq!(BasisWriterKind::default(), BasisWriterKind::Standard);
    }

    /// Creates a 2 MiB basis file and an output file, returning paths.
    /// 2 MiB is above the legacy `MMAP_THRESHOLD` (1 MiB); the applicator must
    /// still open it via the windowed `BufferedMap` reader, never mmap.
    fn make_large_basis(dir: &tempfile::TempDir) -> (std::path::PathBuf, File) {
        let basis_path = dir.path().join("basis.bin");
        let out_path = dir.path().join("out.bin");

        let basis_bytes = vec![0xA5u8; 2 * 1024 * 1024];
        let mut basis_file = File::create(&basis_path).expect("create basis");
        basis_file.write_all(&basis_bytes).expect("write basis");
        basis_file.sync_all().ok();
        drop(basis_file);

        let out = File::create(out_path).expect("create out");
        (basis_path, out)
    }

    #[test]
    fn standard_writer_kind_never_mmaps_large_basis() {
        let dir = tempdir().expect("tempdir");
        let (basis_path, out) = make_large_basis(&dir);
        let config = DeltaApplyConfig {
            sparse: false,
            writer_kind: BasisWriterKind::Standard,
            cow_policy: fast_io::CowPolicy::Auto,
        };
        let verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        let applicator =
            DeltaApplicator::new(out, &config, verifier, None, Some(basis_path.as_path()))
                .expect("construct applicator");
        assert!(applicator.has_basis());
        // The load-bearing correctness invariant: even a 2 MiB basis (above
        // the legacy 1 MiB mmap threshold) with the standard writer must use
        // the windowed read() reader, never mmap. Memory-mapping the basis
        // would raise SIGBUS if another process truncates it mid-transfer;
        // read(2) past the shrunk EOF surfaces as an ordinary io::Error
        // instead (upstream fileio.c:316-319 + map_ptr()).
        assert!(
            !applicator.basis_uses_mmap(),
            "standard writer must read the basis via windowed read(), never mmap"
        );
    }

    #[test]
    fn io_uring_writer_kind_forces_buffered_basis() {
        let dir = tempdir().expect("tempdir");
        let (basis_path, out) = make_large_basis(&dir);
        let config = DeltaApplyConfig {
            sparse: false,
            writer_kind: BasisWriterKind::IoUring,
            cow_policy: fast_io::CowPolicy::Auto,
        };
        let verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        let applicator =
            DeltaApplicator::new(out, &config, verifier, None, Some(basis_path.as_path()))
                .expect("construct applicator");
        assert!(applicator.has_basis());
        // The load-bearing invariant: io_uring writer => never mmap basis.
        // Submitting an mmap-backed pointer to an io_uring SQE either
        // stalls the SQPOLL kernel thread on cold-page faults or raises
        // SIGBUS on concurrent truncation (upstream fileio.c:316-319).
        assert!(
            !applicator.basis_uses_mmap(),
            "io_uring writer must force BufferedMap to keep mmap pointers \
             out of any io_uring SQE (audit F1, fileio.c:256-259)"
        );
    }

    #[test]
    fn applicator_without_basis_reports_no_mmap() {
        let dir = tempdir().expect("tempdir");
        let out = File::create(dir.path().join("out.bin")).expect("create out");
        let config = DeltaApplyConfig {
            sparse: false,
            writer_kind: BasisWriterKind::IoUring,
            cow_policy: fast_io::CowPolicy::Auto,
        };
        let verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        let applicator =
            DeltaApplicator::new(out, &config, verifier, None, None).expect("construct applicator");
        assert!(!applicator.has_basis());
        assert!(!applicator.basis_uses_mmap());
    }

    /// Regression (#277): a basis truncated by another process after the
    /// applicator opened it must surface as an ordinary `io::Error`, never a
    /// `SIGBUS` that kills the process. The pre-fix Standard path mmap'd any
    /// basis of 1 MiB or larger, so dereferencing a block past the shrunk EOF
    /// faulted an unmapped page and raised `SIGBUS` (exit 135 Linux, 138 Darwin).
    /// The windowed `read(2)` reader instead hits EOF early and returns
    /// `UnexpectedEof`. Surviving to the assertion (no signal death) is the
    /// load-bearing part; the error kind pins the graceful-degradation contract.
    #[test]
    fn basis_apply_survives_concurrent_truncation() {
        use std::num::NonZeroU8;

        let dir = tempdir().expect("tempdir");
        let basis_path = dir.path().join("basis.bin");
        let out_path = dir.path().join("out.bin");

        // 2 MiB basis: above the legacy 1 MiB mmap threshold, so the pre-fix
        // Standard path would have mmap'd it.
        const BASIS_LEN: usize = 2 * 1024 * 1024;
        let basis_bytes: Vec<u8> = (0..BASIS_LEN).map(|i| (i % 251) as u8).collect();
        {
            let mut f = File::create(&basis_path).expect("create basis");
            f.write_all(&basis_bytes).expect("write basis");
            f.sync_all().ok();
        }

        // Signature over the full, untruncated basis - the block layout the
        // applicator will index against.
        let layout =
            engine::delta::calculate_signature_layout(engine::delta::SignatureLayoutParams::new(
                BASIS_LEN as u64,
                None,
                protocol::ProtocolVersion::NEWEST,
                NonZeroU8::new(16).unwrap(),
            ))
            .expect("layout");
        let signature = engine::signature::generate_file_signature(
            File::open(&basis_path).expect("reopen basis"),
            layout,
            engine::signature::SignatureAlgorithm::Md4,
        )
        .expect("signature");
        let last_block = (signature.layout().block_count() as usize)
            .checked_sub(1)
            .expect("basis has at least one block");

        let out = File::create(&out_path).expect("create out");
        let config = DeltaApplyConfig {
            sparse: false,
            writer_kind: BasisWriterKind::Standard,
            cow_policy: fast_io::CowPolicy::Auto,
        };
        let verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        let mut applicator = DeltaApplicator::new(
            out,
            &config,
            verifier,
            Some(&signature),
            Some(basis_path.as_path()),
        )
        .expect("construct applicator");
        assert!(
            !applicator.basis_uses_mmap(),
            "basis must not be mmap-backed"
        );

        // Another process truncates the basis to a few KiB while we hold it
        // open. The last block now lies far past the new EOF.
        File::options()
            .write(true)
            .open(&basis_path)
            .expect("reopen for truncation")
            .set_len(8 * 1024)
            .expect("truncate basis");

        // Referencing the now-missing tail block must return an error, not
        // crash the process with a bus error.
        let err = applicator
            .apply_block_ref(last_block)
            .expect_err("block past truncated EOF must return Err, not SIGBUS");
        assert_eq!(
            err.kind(),
            io::ErrorKind::UnexpectedEof,
            "short read past the shrunk basis must surface as UnexpectedEof, got {err:?}",
        );
    }

    /// receiver.c:616-620 - a block reference with a signed layout but no
    /// basis file is the typed refusal the caller names the file in, not a
    /// generic I/O error.
    #[test]
    fn block_ref_without_basis_is_the_typed_refusal() {
        use std::num::NonZeroU8;
        let dir = tempdir().expect("tempdir");
        let basis_path = dir.path().join("basis.bin");
        std::fs::write(&basis_path, vec![7u8; 4096]).expect("write basis");
        let layout =
            engine::delta::calculate_signature_layout(engine::delta::SignatureLayoutParams::new(
                4096,
                None,
                protocol::ProtocolVersion::NEWEST,
                NonZeroU8::new(16).unwrap(),
            ))
            .expect("layout");
        let signature = engine::signature::generate_file_signature(
            File::open(&basis_path).expect("reopen basis"),
            layout,
            engine::signature::SignatureAlgorithm::Md4,
        )
        .expect("signature");
        let out = File::create(dir.path().join("out.bin")).expect("create out");
        let verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::None);
        let mut applicator = DeltaApplicator::new(
            out,
            &DeltaApplyConfig::default(),
            verifier,
            Some(&signature),
            None,
        )
        .expect("construct applicator");
        let err = applicator.apply_block_ref(0).expect_err("no basis");
        assert!(BlockMatchWithoutBasis::is(&err), "{err}");
    }

    /// Applies `block 0, 2 KiB literal, block 2` over a 4 MiB basis (2 KiB
    /// blocks) and returns the touched-block count.
    fn touched_blocks_for(updating_basis: bool) -> u64 {
        use std::num::NonZeroU8;

        let dir = tempdir().expect("tempdir");
        let basis_path = dir.path().join("basis.bin");
        const BASIS_LEN: usize = 4 * 1024 * 1024;
        let basis_bytes: Vec<u8> = (0..BASIS_LEN).map(|i| (i % 251) as u8).collect();
        std::fs::write(&basis_path, &basis_bytes).expect("write basis");
        let layout =
            engine::delta::calculate_signature_layout(engine::delta::SignatureLayoutParams::new(
                BASIS_LEN as u64,
                None,
                protocol::ProtocolVersion::NEWEST,
                NonZeroU8::new(16).unwrap(),
            ))
            .expect("layout");
        let signature = engine::signature::generate_file_signature(
            File::open(&basis_path).expect("reopen basis"),
            layout,
            engine::signature::SignatureAlgorithm::Md4,
        )
        .expect("signature");
        let block_len = signature.layout().block_length().get() as usize;
        assert_eq!(
            block_len, 2048,
            "upstream sizes a 4 MiB file's blocks at 2 KiB"
        );

        let out = File::create(dir.path().join("out.bin")).expect("create out");
        let verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::None);
        let mut applicator = DeltaApplicator::new(
            out,
            &DeltaApplyConfig::default(),
            verifier,
            Some(&signature),
            Some(basis_path.as_path()),
        )
        .expect("construct applicator")
        .with_updating_basis(updating_basis);
        applicator.apply_block_ref(0).expect("block 0");
        applicator
            .apply_literal(&vec![0xEEu8; block_len])
            .expect("literal");
        applicator.apply_block_ref(2).expect("block 2");
        // CSUM_NONE's whole-file sum is a single zero byte on the wire.
        let (_, result) = applicator
            .finish(&mut io::Cursor::new([0u8]), None)
            .expect("finish");
        result.touched_blocks_4k
    }

    /// WHY: when the basis is the destination being updated in place, a block
    /// already at its own offset is seeked past upstream (skip_matched) and is
    /// not a touched block - only the literal's block counts. A temp-file
    /// rebuild writes the matched blocks too, so they count.
    /// upstream: receiver.c:640-645, fileio.c:294-313.
    #[test]
    fn in_place_matched_blocks_are_not_touched() {
        assert_eq!(touched_blocks_for(true), 1);
        assert_eq!(touched_blocks_for(false), 2);
    }

    fn md5_of(parts: &[&[u8]]) -> Vec<u8> {
        let mut verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        for part in parts {
            verifier.update(part);
        }
        let mut digest = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        let len = verifier.finalize_into(&mut digest);
        digest[..len].to_vec()
    }

    /// Replays an `--append` delta in place: the destination holds `kept`,
    /// the delta carries `tail` as one literal and `recorded` as the sender's
    /// whole-file sum. Returns the file and whether verification passed.
    fn append_in_place(
        kept: &[u8],
        tail: &[u8],
        verify_prefix: bool,
        recorded: &[u8],
    ) -> (Vec<u8>, bool) {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("f");
        std::fs::write(&path, kept).expect("write prefix");
        let out = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open in place");
        let mut applicator = DeltaApplicator::new(
            out,
            &DeltaApplyConfig::default(),
            ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5),
            None,
            Some(path.as_path()),
        )
        .expect("construct applicator")
        .with_updating_basis(true)
        .starting_at(kept.len() as u64, verify_prefix)
        .expect("start after the prefix");
        applicator.apply_literal(tail).expect("tail");
        let verified = applicator
            .finish(&mut io::Cursor::new(recorded.to_vec()), None)
            .is_ok();
        (std::fs::read(&path).expect("read back"), verified)
    }

    /// Kept prefix spanning more than one `CHUNK_SIZE` step, and a tail.
    fn append_fixture() -> (Vec<u8>, Vec<u8>) {
        let kept = (0..crate::constants::CHUNK_SIZE * 2 + 123)
            .map(|i| (i % 253) as u8)
            .collect();
        let tail = (0..5000).map(|i| (i % 241) as u8 ^ 0x5a).collect();
        (kept, tail)
    }

    /// WHY: under `--append` the sender sends only the bytes after the
    /// receiver's kept prefix, so the reconstruction must write them after
    /// it; writing at offset 0 would overwrite the prefix and lose data while
    /// the plain `--append` sum (tail only) still verifies.
    /// upstream: receiver.c:544-545 - `offset = sum.flength`, then lseek.
    #[test]
    fn append_writes_the_tail_after_the_kept_prefix() {
        let (kept, tail) = append_fixture();
        let (file, verified) = append_in_place(&kept, &tail, false, &md5_of(&[&tail]));
        assert!(verified, "--append sums only the tail");
        assert_eq!(file, [kept, tail].concat());
    }

    /// WHY: `--append-verify` sums the whole file on the sender, so the
    /// receiver must feed its kept prefix into the sum first; a prefix that
    /// differs from the sender's must then fail verification so the file is
    /// redone instead of silently kept.
    /// upstream: receiver.c:529-541 - `sum_update()` over `[0, flength)`.
    #[test]
    fn append_verify_checks_the_kept_prefix() {
        let (kept, tail) = append_fixture();
        let whole = md5_of(&[&kept, &tail]);
        let (file, verified) = append_in_place(&kept, &tail, true, &whole);
        assert!(verified, "matching prefix plus tail verifies");
        assert_eq!(file, [kept.clone(), tail.clone()].concat());

        let mut stale = kept;
        stale[crate::constants::CHUNK_SIZE + 7] ^= 0xff;
        let (_, verified) = append_in_place(&stale, &tail, true, &whole);
        assert!(
            !verified,
            "a prefix that differs from the sender's must fail"
        );
    }

    #[test]
    fn should_try_kernel_copy_requires_noop_verifier() {
        // CSUM_NONE -> fast path eligible.
        let none = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::None);
        assert!(DeltaApplicator::should_try_kernel_copy(
            &none,
            None,
            fast_io::COPY_BASIS_RANGE_MIN_BYTES,
        ));
        // Any active digest -> declined; the fast path cannot feed the
        // verifier without re-reading the bytes it just elided.
        let md5 = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        assert!(!DeltaApplicator::should_try_kernel_copy(
            &md5,
            None,
            fast_io::COPY_BASIS_RANGE_MIN_BYTES,
        ));
    }

    #[test]
    fn should_try_kernel_copy_declines_when_sparse() {
        let none = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::None);
        let sparse = SparseWriteState::new();
        // Sparse needs zero-run scanning; cannot delegate to kernel copy.
        assert!(!DeltaApplicator::should_try_kernel_copy(
            &none,
            Some(&sparse),
            fast_io::COPY_BASIS_RANGE_MIN_BYTES,
        ));
    }

    #[test]
    fn should_try_kernel_copy_declines_below_min_bytes() {
        let none = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::None);
        // Tiny ranges hit the syscall-cost wall before they amortize.
        assert!(!DeltaApplicator::should_try_kernel_copy(
            &none,
            None,
            fast_io::COPY_BASIS_RANGE_MIN_BYTES - 1,
        ));
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn resolve_same_fs_marks_two_files_in_same_tempdir() {
        // Both files in the same tempdir live on the same filesystem under
        // every supported test runner; the resolver must agree.
        let dir = tempdir().expect("tempdir");
        let a = File::create(dir.path().join("a")).expect("create a");
        let b = File::create(dir.path().join("b")).expect("create b");
        assert_eq!(
            DeltaApplicator::resolve_same_fs(&a, &b),
            SameFsCache::SameFs,
        );
    }

    /// Range below `CLONE_FILE_RANGE_MIN_BYTES` declines without
    /// touching the filesystem so tail blocks do not burn an ioctl.
    #[test]
    fn try_clone_basis_range_declines_below_threshold() {
        let dir = tempdir().expect("tempdir");
        let basis = File::create(dir.path().join("basis")).expect("basis");
        let dest = File::create(dir.path().join("dest")).expect("dest");
        let mut cache = ReflinkRangeCache::Unresolved;
        let mut same_fs = SameFsCache::Unresolved;
        let result = DeltaApplicator::try_clone_basis_range(
            &basis,
            0,
            &dest,
            0,
            (fast_io::CLONE_FILE_RANGE_MIN_BYTES - 1) as usize,
            fast_io::CowPolicy::Auto,
            &mut cache,
            &mut same_fs,
        )
        .expect("declines silently");
        assert!(!result);
        // Predicate must NOT poison the cache when it declines purely on
        // size grounds - a subsequent large eligible token should still try.
        assert_eq!(cache, ReflinkRangeCache::Unresolved);
        // The size check runs before the same-fs probe, so no device lookup
        // should have happened.
        assert_eq!(same_fs, SameFsCache::Unresolved);
    }

    /// Misaligned basis offset declines without an ioctl.
    /// `FICLONERANGE` rejects unaligned ranges with EINVAL; the predicate
    /// front-runs that check.
    #[test]
    fn try_clone_basis_range_declines_on_unaligned_basis_offset() {
        let dir = tempdir().expect("tempdir");
        let basis = File::create(dir.path().join("basis")).expect("basis");
        let dest = File::create(dir.path().join("dest")).expect("dest");
        let mut cache = ReflinkRangeCache::Unresolved;
        let mut same_fs = SameFsCache::Unresolved;
        let result = DeltaApplicator::try_clone_basis_range(
            &basis,
            1,
            &dest,
            0,
            REFLINK_BLOCK_ALIGNMENT as usize * 8,
            fast_io::CowPolicy::Auto,
            &mut cache,
            &mut same_fs,
        )
        .expect("declines silently");
        assert!(!result);
        assert_eq!(cache, ReflinkRangeCache::Unresolved);
        assert_eq!(same_fs, SameFsCache::Unresolved);
    }

    /// Misaligned destination offset declines without an ioctl.
    #[test]
    fn try_clone_basis_range_declines_on_unaligned_dest_offset() {
        let dir = tempdir().expect("tempdir");
        let basis = File::create(dir.path().join("basis")).expect("basis");
        let dest = File::create(dir.path().join("dest")).expect("dest");
        let mut cache = ReflinkRangeCache::Unresolved;
        let mut same_fs = SameFsCache::Unresolved;
        let result = DeltaApplicator::try_clone_basis_range(
            &basis,
            0,
            &dest,
            1024,
            REFLINK_BLOCK_ALIGNMENT as usize * 8,
            fast_io::CowPolicy::Auto,
            &mut cache,
            &mut same_fs,
        )
        .expect("declines silently");
        assert!(!result);
        assert_eq!(cache, ReflinkRangeCache::Unresolved);
        assert_eq!(same_fs, SameFsCache::Unresolved);
    }

    /// Once the cache is `Declined` the predicate short-circuits
    /// even for aligned, large enough ranges. This is the "one ioctl per
    /// file" invariant that keeps non-reflink filesystems from paying a
    /// per-token cost.
    #[test]
    fn try_clone_basis_range_short_circuits_when_declined() {
        let dir = tempdir().expect("tempdir");
        let basis = File::create(dir.path().join("basis")).expect("basis");
        let dest = File::create(dir.path().join("dest")).expect("dest");
        let mut cache = ReflinkRangeCache::Declined;
        let mut same_fs = SameFsCache::Unresolved;
        let result = DeltaApplicator::try_clone_basis_range(
            &basis,
            0,
            &dest,
            0,
            REFLINK_BLOCK_ALIGNMENT as usize * 16,
            fast_io::CowPolicy::Auto,
            &mut cache,
            &mut same_fs,
        )
        .expect("declines silently");
        assert!(!result);
        assert_eq!(cache, ReflinkRangeCache::Declined);
    }

    /// A cross-filesystem basis/destination pair declines without
    /// issuing the `FICLONERANGE` ioctl. The range here is aligned and large
    /// enough to clear the size and alignment gates, so the decline can only
    /// come from the same-fs guard. The reflink cache stays `Unresolved` -
    /// the device mismatch is not a filesystem capability verdict, so a later
    /// same-fs token must still be allowed to try.
    #[test]
    fn try_clone_basis_range_declines_on_different_filesystem() {
        let dir = tempdir().expect("tempdir");
        let basis = File::create(dir.path().join("basis")).expect("basis");
        let dest = File::create(dir.path().join("dest")).expect("dest");
        let mut cache = ReflinkRangeCache::Unresolved;
        let mut same_fs = SameFsCache::DifferentFs;
        let result = DeltaApplicator::try_clone_basis_range(
            &basis,
            0,
            &dest,
            0,
            REFLINK_BLOCK_ALIGNMENT as usize * 16,
            fast_io::CowPolicy::Auto,
            &mut cache,
            &mut same_fs,
        )
        .expect("declines silently");
        assert!(!result);
        assert_eq!(cache, ReflinkRangeCache::Unresolved);
        assert_eq!(same_fs, SameFsCache::DifferentFs);
    }

    /// Encodes a plain (uncompressed) delta: literal token, match token, End,
    /// then the trailing whole-file checksum. Mirrors the sender's wire layout
    /// (`encode_plain` + `append_checksum` in the equivalence test).
    fn plain_delta_with_match(digest_len: usize) -> Vec<u8> {
        let mut wire = Vec::new();
        // Literal token: positive length, then that many data bytes.
        let literal = b"abc";
        wire.extend_from_slice(&(literal.len() as i32).to_le_bytes());
        wire.extend_from_slice(literal);
        // Block-match token for basis index 0: encoded as -(idx + 1).
        let match_idx: i32 = 0;
        wire.extend_from_slice(&(-(match_idx + 1)).to_le_bytes());
        // End marker.
        wire.extend_from_slice(&0_i32.to_le_bytes());
        // Trailing whole-file checksum (arbitrary bytes; discard never verifies).
        wire.extend(std::iter::repeat_n(0xEE_u8, digest_len));
        wire
    }

    /// The discard path MUST consume the ENTIRE per-file frame - every delta
    /// token AND the trailing checksum. If a single byte is left behind, the
    /// next NDX read parses leftover delta bytes as a frame header and the
    /// whole session desyncs (upstream: `discard_receive_data` at
    /// receiver.c:696 exists precisely to keep the stream aligned when the
    /// receiver never writes the file). This test pins that WHY: after a
    /// discard the reader is positioned exactly at end-of-frame, with no
    /// trailing bytes and no error - even when the delta contains a
    /// block-match token with no basis (receiver.c:616-624).
    #[test]
    fn discard_drains_plain_delta_with_match_token_to_exact_end() {
        let digest_len = 16;
        let frame = plain_delta_with_match(digest_len);
        // A sentinel NDX follows the frame; discard must NOT touch it.
        let mut wire = frame.clone();
        let sentinel = 0x1234_5678_u32.to_le_bytes();
        wire.extend_from_slice(&sentinel);

        let mut cursor = io::Cursor::new(wire);
        let mut token_reader = TokenReader::new(None, 31).expect("plain reader");

        let discarded =
            discard_delta_stream(&mut cursor, &mut token_reader, one_block_head(), digest_len)
                .expect("drains cleanly");
        // upstream: receiver.c:574, :596 - discarded data still counts.
        assert_eq!(
            discarded,
            DiscardedDelta {
                literal_bytes: 3,
                matched_bytes: 700,
            }
        );

        // The cursor is positioned exactly after the frame: the next 4 bytes
        // are the untouched sentinel NDX, proving no desync.
        assert_eq!(cursor.position(), frame.len() as u64);
        let mut next = [0u8; 4];
        cursor.read_exact(&mut next).expect("sentinel intact");
        assert_eq!(next, sentinel);
    }

    /// upstream: token.c:289-314 `simple_recv_token()` - a run may be longer
    /// than one chunk and is read chunk by chunk. A length the stream does not
    /// hold therefore ends at the end of the stream, whatever its value.
    #[test]
    fn discard_reads_a_long_run_and_ends_a_false_one_at_the_end() {
        let digest_len = 16;
        let run = crate::constants::CHUNK_SIZE * 2 + 5;
        let mut wire = (run as i32).to_le_bytes().to_vec();
        wire.resize(wire.len() + run, b'x');
        wire.extend_from_slice(&0_i32.to_le_bytes());
        wire.resize(wire.len() + digest_len, 0);
        let end = wire.len() as u64;
        let mut cursor = io::Cursor::new(wire);
        let mut token_reader = TokenReader::new(None, 31).expect("plain reader");
        let discarded = discard_recorded_delta(&mut cursor, &mut token_reader, None, digest_len)
            .expect("drains cleanly");
        assert_eq!(
            (discarded.literal_bytes, cursor.position()),
            (run as u64, end)
        );

        let mut cursor = io::Cursor::new(i32::MAX.to_le_bytes().to_vec());
        let err = discard_recorded_delta(&mut cursor, &mut token_reader, None, digest_len)
            .expect_err("the run is not there");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// Discarding is not a licence to accept any index: upstream bounds the
    /// token by the echoed `sum_head` before it tests `fd` or `mapbuf`
    /// (receiver.c:585-589), so a match past that count ends the run with
    /// RERR_PROTOCOL even though no basis byte would have been read.
    #[test]
    fn discard_refuses_a_match_past_the_echoed_count() {
        let digest_len = 16;
        let mut cursor = io::Cursor::new(plain_delta_with_match(digest_len));
        let mut token_reader = TokenReader::new(None, 31).expect("plain reader");

        let err = discard_delta_stream(&mut cursor, &mut token_reader, None, digest_len)
            .expect_err("a whole-file head describes no block 0");
        assert_eq!(
            err.to_string(),
            "Invalid block index 0 (count=0) [receiver]"
        );
        assert!(
            err.get_ref()
                .and_then(|inner| inner.downcast_ref::<protocol::ProtocolViolation>())
                .is_some(),
            "must map to RERR_PROTOCOL (2)"
        );
    }

    /// A truncated frame (delta drained but trailing checksum missing) must
    /// surface as an error, not silently succeed - a short read here means the
    /// peer died mid-frame and the caller must abort rather than proceed to the
    /// next NDX on a broken stream.
    #[test]
    fn discard_errors_when_trailing_checksum_is_missing() {
        let digest_len = 16;
        let mut wire = Vec::new();
        let match_idx: i32 = 0;
        wire.extend_from_slice(&(-(match_idx + 1)).to_le_bytes()); // match token
        wire.extend_from_slice(&0_i32.to_le_bytes()); // End
        // Deliberately omit the trailing checksum bytes.

        let mut cursor = io::Cursor::new(wire);
        let mut token_reader = TokenReader::new(None, 31).expect("plain reader");

        let err =
            discard_delta_stream(&mut cursor, &mut token_reader, one_block_head(), digest_len)
                .expect_err("truncated frame must error");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// End-to-end intent of the temp-create-fail path: after the receiver
    /// drains a discarded delta it records IOERR_GENERAL, which MUST map to
    /// exit 23 (RERR_PARTIAL) - matching upstream's
    /// FERROR_XFER -> got_xfer_error -> _exit(RERR_PARTIAL) (log.c:338,
    /// main.c:1710-1711). This pins WHY the receiver sets the flag rather than
    /// aborting: the transfer is partial, not fatal (exit 12), and the drained
    /// stream keeps every subsequent file intact.
    #[test]
    fn discarded_file_maps_to_partial_transfer_exit_23() {
        use crate::generator::io_error_flags::{IOERR_GENERAL, to_exit_code};

        let digest_len = 16;
        let frame = plain_delta_with_match(digest_len);
        let mut cursor = io::Cursor::new(frame.clone());
        let mut token_reader = TokenReader::new(None, 31).expect("plain reader");

        // Draining must succeed (no crash, no propagated open error).
        discard_delta_stream(&mut cursor, &mut token_reader, one_block_head(), digest_len)
            .expect("drains cleanly");
        assert_eq!(cursor.position(), frame.len() as u64);

        // The receiver ORs IOERR_GENERAL for the failed file; that bit is the
        // exit-code signal.
        let io_error = IOERR_GENERAL;
        assert_eq!(
            to_exit_code(io_error),
            23,
            "temp-create failure must yield RERR_PARTIAL (exit 23), not fatal (12)"
        );
    }
}
