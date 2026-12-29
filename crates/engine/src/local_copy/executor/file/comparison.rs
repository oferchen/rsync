//! File comparison and skip-decision logic for local copies.

use std::fs;
use std::io;
use std::num::{NonZeroU8, NonZeroU32};
use std::path::Path;
use std::time::SystemTime;

use metadata::ModifyWindow;

use crate::delta::{
    DeltaSignatureIndex, SignatureLayout, SignatureLayoutError, SignatureLayoutParams,
    calculate_signature_layout,
};
use crate::local_copy::executor::directory::pair_checksums_match;
use crate::local_copy::{DeltaBasis, LocalCopyError, full_fname, upstream_io_error};
use crate::signature::{
    PARALLEL_THRESHOLD_BYTES, SignatureAlgorithm, SignatureError, generate_file_signature,
    generate_file_signature_windowed,
};
use ::signature::{MAX_SUM_LENGTH, SHORT_SUM_LENGTH};

use protocol::ProtocolVersion;
use protocol::wire::SumHead;

/// Returns `true` when a source and destination are the same rsync file type
/// for the purposes of the `--update` skip decision.
///
/// Mirrors upstream `generator.c:697 get_file_type()`, which buckets modes into
/// regular / symlink / directory / special / device / unsupported. The
/// `--update` skip only fires when both sides land in the same bucket
/// (`stype == ftype`), so e.g. a regular-file source over a symlink destination
/// is never skipped even when the symlink is newer.
///
/// The destination metadata must come from an lstat (`symlink_metadata`) so a
/// symlink destination reports as a symlink rather than its target's type,
/// matching upstream's `link_stat` of the destination.
fn same_file_type(source: &fs::Metadata, destination: &fast_io::EntryMetadata) -> bool {
    let src = source.file_type();
    let dst = destination;
    // upstream: get_file_type() collapses everything that is not a regular
    // file, symlink, or directory into the SPECIAL/DEVICE/UNSUPPORTED buckets.
    // For local copies the only source types that reach this comparison are
    // regular files, symlinks, and directories, so an exact match on those
    // three (with "other" collapsed) reproduces `stype == ftype`.
    if src.is_file() {
        return dst.is_file();
    }
    if src.is_symlink() {
        return dst.is_symlink();
    }
    if src.is_dir() {
        return dst.is_dir();
    }
    // Both sides are some non-regular, non-symlink, non-directory type.
    !dst.is_file() && !dst.is_symlink() && !dst.is_dir()
}

/// Returns `true` when `--update` should skip this file because the
/// destination is not older than the source by more than `modify_window`.
///
/// Mirrors upstream `generator.c:2580`:
/// ```c
/// if (update_only > 0 && statret == 0 && stype == ftype
///     && file->modtime - sx.st.st_mtime < modify_window)
/// ```
///
/// The `stype == ftype` clause is essential: `--update` only skips when the
/// destination is the same file type as the source. A destination of a
/// different type (e.g. a symlink where the source is a regular file, or a
/// directory where the source is a file) is always updated, even when its
/// mtime is newer.
///
/// With `modify_window == 0` (the default), the destination must be strictly
/// newer by at least one whole second to trigger a skip. With
/// `modify_window > 0`, timestamps within the tolerance are treated as equal,
/// so the source must be newer by at least `modify_window` seconds for the
/// copy to proceed.
///
/// The comparison is performed at whole-second (`time_t`) granularity, exactly
/// like upstream: both `file->modtime` and `sx.st.st_mtime` are `time_t`
/// values, so a purely sub-second (nanosecond) difference never makes the
/// destination "newer". This matters for equal-mtime files whose two sides
/// were written a few nanoseconds apart (e.g. the exclude testsuite's
/// `same-newness`): upstream still itemizes them `.f` (unchanged) rather than
/// skipping them as newer.
pub(crate) fn destination_is_newer(
    source: &fs::Metadata,
    destination: &fast_io::EntryMetadata,
    modify_window: ModifyWindow,
) -> bool {
    // upstream: generator.c:2579 - the `stype == ftype` guard means a
    // type-mismatched destination is never skipped by `--update`.
    if !same_file_type(source, destination) {
        return false;
    }
    match (source.modified(), destination.modified()) {
        (Ok(src), Ok(dst)) => {
            // upstream: generator.c:2580
            //   file->modtime - sx.st.st_mtime < modify_window
            // Both operands are whole-second `time_t` values and the signed
            // `int modify_window` is used directly, so the destination counts as
            // "newer" (skip the copy) only when the source second is smaller
            // than the destination second by more than the window. A negative
            // window (nsec-exact mode) simply makes the threshold negative; a
            // sub-second-only difference collapses to zero and is never a skip.
            let src_sec = unix_seconds(src);
            let dst_sec = unix_seconds(dst);
            let window_secs = modify_window.as_secs();
            src_sec - dst_sec < window_secs
        }
        _ => false,
    }
}

/// The strong-sum length a pass starts `sum_sizes_sqroot()` from.
///
/// upstream: io.c:83 starts `csum_length` at `SHORT_SUM_LENGTH`; the phase-2
/// resend switches it to `SUM_LENGTH` (generator.c:3140, receiver.c:1029) and
/// the first pass after it switches back (generator.c:3169, receiver.c:1039).
pub(crate) fn block_sum_length(redoing: bool) -> NonZeroU8 {
    let length = if redoing {
        MAX_SUM_LENGTH
    } else {
        SHORT_SUM_LENGTH
    };
    NonZeroU8::new(length).expect("strong sum lengths are non-zero")
}

/// Builds a delta signature from an existing destination file.
///
/// `algorithm` is the block strong checksum (upstream `xfer_sum_nni`) and
/// `csum_length` the pass's starting strong-sum length (see
/// [`block_sum_length`]). The block sums are truncated to the `s2length`
/// upstream's `sum_sizes_sqroot()` picks, exactly as upstream sends them, so a
/// short sum can match the wrong block; the delta loop's whole-file sums
/// catch that the way upstream's receiver does.
///
/// Returns `None` for empty files or when signature generation fails
/// for non-I/O reasons. Used by the delta transfer path to compute
/// block matches against the existing content.
pub(crate) fn build_delta_signature(
    destination: &Path,
    metadata: &fast_io::EntryMetadata,
    block_size_override: Option<NonZeroU32>,
    algorithm: SignatureAlgorithm,
    csum_length: NonZeroU8,
) -> Result<Option<DeltaSignatureIndex>, LocalCopyError> {
    build_basis_signature(
        destination,
        metadata,
        block_size_override,
        algorithm,
        csum_length,
        DeltaBasis::Separate,
    )
}

/// The block layout `sum_sizes_sqroot()` picks for a basis of `length` bytes.
fn basis_layout(
    length: u64,
    block_size_override: Option<NonZeroU32>,
    algorithm: SignatureAlgorithm,
    csum_length: NonZeroU8,
) -> Result<SignatureLayout, SignatureLayoutError> {
    // upstream: generator.c:802 `max_s2length = MIN(SUM_LENGTH, xfer_sum_len)`
    let digest_len = NonZeroU8::new(algorithm.digest_len().min(usize::from(MAX_SUM_LENGTH)) as u8)
        .expect("strong checksum digest length must be non-zero");
    let params = SignatureLayoutParams::new(
        length,
        block_size_override,
        ProtocolVersion::NEWEST,
        csum_length,
    )
    .with_transfer_digest_length(digest_len);
    calculate_signature_layout(params)
}

/// The sum head an `--append` transfer carries: the geometry
/// `sum_sizes_sqroot()` picks for the `length` bytes the destination already
/// holds, sent without any block sums.
///
/// The receiver turns `count`, `blength` and `remainder` back into the length
/// of the kept prefix, so the head is what tells a batch replay where the
/// recorded tail starts.
///
/// upstream: generator.c:2904-2915 generate_and_send_sums() writes the head and
/// returns before the sums under `append_mode > 0`; sender.c:367-371
/// receive_sums() derives `flength` from it.
pub(crate) fn append_sum_head(
    length: u64,
    block_size_override: Option<NonZeroU32>,
    algorithm: SignatureAlgorithm,
    csum_length: NonZeroU8,
) -> Result<SumHead, LocalCopyError> {
    let reject = |detail: String| {
        LocalCopyError::io(
            "derive append sum_head",
            std::path::PathBuf::new(),
            io::Error::new(io::ErrorKind::InvalidData, detail),
        )
    };
    let layout = basis_layout(length, block_size_override, algorithm, csum_length)
        .map_err(|error| reject(error.to_string()))?;
    let count = u32::try_from(layout.block_count()).map_err(|_| {
        reject(format!(
            "block count {} exceeds the wire field",
            layout.block_count()
        ))
    })?;
    SumHead::with_blocks(
        count,
        layout.block_length().get(),
        u32::from(layout.strong_sum_length().get()),
        layout.remainder(),
    )
    .map_err(|error| reject(error.to_string()))
}

/// [`build_delta_signature`] for a basis opened the way its `role` requires.
pub(crate) fn build_basis_signature(
    destination: &Path,
    metadata: &fast_io::EntryMetadata,
    block_size_override: Option<NonZeroU32>,
    algorithm: SignatureAlgorithm,
    csum_length: NonZeroU8,
    role: DeltaBasis,
) -> Result<Option<DeltaSignatureIndex>, LocalCopyError> {
    let length = metadata.len();
    if length == 0 {
        return Ok(None);
    }

    let Ok(layout) = basis_layout(length, block_size_override, algorithm, csum_length) else {
        return Ok(None);
    };

    // upstream: generator.c:2789-2803 - a basis that does not open is reported
    // with `rsyserr(FERROR, ...)`, which leaves the exit code alone
    // (log.c:606-607), and the file is then sent whole as if it were missing.
    let basis = match role.open(destination) {
        Ok(basis) => basis,
        Err(error) => {
            eprintln!(
                "rsync: [generator] failed to open {}, continuing: {}",
                full_fname(destination),
                upstream_io_error(&error)
            );
            return Ok(None);
        }
    };

    // Computing the basis block checksums (the delta signature) is the
    // single-threaded hot path of a delta transfer: perf shows md4::compress
    // plus generate_file_signature pinning one core. For a large basis, fan
    // the per-block rolling+strong checksums across the rayon pool with the
    // bounded-memory windowed generator. Its output is byte-identical to the
    // sequential path; below the threshold the rayon overhead would dominate,
    // so stay sequential there.
    let signature_result = if length >= PARALLEL_THRESHOLD_BYTES {
        generate_file_signature_windowed(basis, layout, algorithm)
    } else {
        generate_file_signature(basis, layout, algorithm)
    };
    let signature = match signature_result {
        Ok(signature) => signature,
        Err(SignatureError::Io(error)) => {
            return Err(LocalCopyError::io(
                "read existing destination",
                destination.to_path_buf(),
                error,
            ));
        }
        Err(_) => return Ok(None),
    };

    // A local copy plays the generator role too, so upstream prints the
    // generator's DELTASUM lines for the basis it just checksummed. This is the
    // local counterpart of `receiver::basis::generate_basis_signature`.
    //
    // upstream: generator.c:2827-2830 `gen mapped`, :856-861 the geometry
    // `sum_sizes_sqroot()` chose, :897-902 one line per generated chunk. The
    // `generating and sending sums for %d` line (generator.c:2832) has NO local
    // analogue: nothing is sent, and the local executor carries no wire file
    // index to name - upstream's local run has one only because it really does
    // drive a generator over a socketpair. Naming a fabricated index here would
    // be inventing output, so the line is deliberately absent.
    //
    // The name is the basis path as this executor holds it. Upstream prints
    // `fnamecmp`, which is relative because upstream chdir'd into the
    // destination root; the local executor never chdirs, so the spelling is
    // whatever the operand resolved to.
    matching::trace_deltasum::trace_gen_mapped(&destination.display(), length);
    matching::trace_deltasum::trace_sum_geometry(
        layout.block_count(),
        layout.remainder(),
        layout.block_length().get() as usize,
        layout.strong_sum_length().get(),
        length,
    );
    let block_length = u64::from(layout.block_length().get());
    for (position, block) in signature.blocks().iter().enumerate() {
        matching::trace_deltasum::trace_gen_chunk(
            position as u64,
            position as u64 * block_length,
            block.len(),
            block.rolling().value(),
        );
    }

    Ok(DeltaSignatureIndex::from_signature(&signature, algorithm))
}

/// Parameters for deciding whether to skip copying a file.
///
/// This struct collects all the information needed to determine if a
/// destination file is already in sync with its source.
pub(crate) struct CopyComparison<'a> {
    pub(crate) source_path: &'a Path,
    pub(crate) source: &'a fs::Metadata,
    pub(crate) destination_path: &'a Path,
    pub(crate) destination: &'a fast_io::EntryMetadata,
    pub(crate) size_only: bool,
    pub(crate) ignore_times: bool,
    pub(crate) checksum: bool,
    pub(crate) checksum_algorithm: SignatureAlgorithm,
    pub(crate) modify_window: ModifyWindow,
    /// Prefetched checksum match result from parallel computation.
    ///
    /// When `Some(true)`, checksums were pre-computed and match (skip copy).
    /// When `Some(false)`, checksums were pre-computed and differ (need copy).
    /// When `None`, no prefetched result available (compute on-demand).
    pub(crate) prefetched_match: Option<bool>,
}

/// Returns `true` when a `--fake-super` source placeholder and its
/// destination describe different device/special nodes.
///
/// Under `--fake-super` a device/FIFO/socket is stored as a regular
/// placeholder whose `user.rsync.%stat` xattr carries the real mode and rdev.
/// The placeholder contents (and hence size/mtime) can be identical while the
/// encoded device numbers differ, so upstream's `quick_check_ok()` compares
/// the virtualised `st_mode`/`st_rdev` rather than the on-disk file. This
/// helper reproduces that comparison so the quick-check and itemize columns
/// react to an rdev/type change. Regular `%stat` shims fall back to the normal
/// size+time check by returning `false`.
///
/// # Upstream Reference
///
/// - `generator.c:quick_check_ok()` - compares `st_rdev` for `IS_DEVICE`.
/// - `xattrs.c:1263 get_stat_xattr()` - source of the virtualised stat.
#[cfg(all(unix, feature = "xattr"))]
pub(crate) fn fake_super_stat_differs(
    source: Option<&::metadata::FakeSuperStat>,
    destination: &Path,
) -> bool {
    let Some(src) = source else {
        return false;
    };
    // Only devices and special files use the rdev/type comparison; a regular
    // (or type-less) placeholder keeps the standard size+time quick-check.
    let src_ifmt = src.mode & 0o170000;
    if src_ifmt == 0 || src_ifmt == 0o100000 {
        return false;
    }
    match ::metadata::load_fake_super(destination) {
        Ok(Some(dst)) => src.mode != dst.mode || src.rdev != dst.rdev,
        // A destination lacking the shim cannot match the encoded node.
        _ => true,
    }
}

/// Determines whether a file copy should be skipped.
///
/// Returns `true` if the destination file is already in sync with the source
/// based on the configured comparison criteria (size, time, checksum).
///
/// When `prefetched_match` is provided, it's used directly for checksum
/// comparisons instead of recomputing the checksums.
pub(crate) fn should_skip_copy(params: CopyComparison<'_>) -> bool {
    let CopyComparison {
        source_path,
        source,
        destination_path,
        destination,
        size_only,
        ignore_times,
        checksum,
        checksum_algorithm,
        modify_window,
        prefetched_match,
    } = params;
    if !destination.is_file() || destination.len() != source.len() {
        return false;
    }

    if checksum {
        return prefetched_match.unwrap_or_else(|| {
            files_checksum_match(source_path, destination_path, checksum_algorithm).unwrap_or(false)
        });
    }

    // Upstream: generator.c:quick_check_ok() checks size_only before ignore_times.
    // When both flags are set, size_only wins (skip if sizes match).
    if size_only {
        return true;
    }

    if ignore_times {
        return false;
    }

    match (source.modified(), destination.modified()) {
        (Ok(src), Ok(dst)) => system_time_within_window(src, dst, modify_window),
        _ => false,
    }
}

/// Returns the whole-second UNIX timestamp for `time`, discarding any
/// sub-second component.
///
/// Floors toward negative infinity so pre-epoch timestamps map to the same
/// second regardless of their fractional part, mirroring the `time_t`
/// truncation upstream applies before comparing modification times.
fn unix_seconds(time: SystemTime) -> i64 {
    unix_sec_nsec(time).0
}

/// Returns the whole-second UNIX timestamp and its non-negative nanosecond
/// remainder, both floored toward negative infinity.
///
/// The nanosecond component matches the POSIX `st_mtim.tv_nsec` convention
/// (always in `[0, 1_000_000_000)` and measured up from the floored second),
/// so a negative-window (`--modify-window < 0`) comparison sees the same
/// nanosecond values upstream's `same_time()` compares.
fn unix_sec_nsec(time: SystemTime) -> (i64, u32) {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(diff) => (diff.as_secs() as i64, diff.subsec_nanos()),
        Err(error) => {
            let diff = error.duration();
            let nsec = diff.subsec_nanos();
            if nsec == 0 {
                (-(diff.as_secs() as i64), 0)
            } else {
                // A non-zero sub-second remainder means the instant lands
                // strictly before the flooring boundary, so subtract one to
                // floor and re-express the nanoseconds up from that second.
                (-(diff.as_secs() as i64) - 1, 1_000_000_000 - nsec)
            }
        }
    }
}

/// Returns `true` when two timestamps are the "same" under `--modify-window`.
///
/// This is a direct port of upstream `util1.c:same_time()`, which the generator
/// consults through `quick_check_ok()` for the quick-check skip decision. Both
/// timestamps are first truncated to whole seconds (mirroring the `time_t`
/// storage of `st_mtime` / `file->modtime`), then:
///
/// - `window == 0`: the seconds must be exactly equal (`f1_sec == f2_sec`), so a
///   destination that only differs in the fractional second is still up-to-date.
/// - `window > 0`: a SYMMETRIC whole-second tolerance applies, matching upstream
///   `f2_sec > f1_sec ? f2_sec - f1_sec <= modify_window : f1_sec - f2_sec <=
///   modify_window` -- i.e. `|a_sec - b_sec| <= window_secs`. Nanoseconds do not
///   figure into the window check ("time windows don't care about that").
/// - `window < 0`: a nanosecond-exact comparison applies - the seconds AND the
///   nanoseconds must match (upstream `modify_window < 0`, util1.c:1871).
///
/// upstream: util1.c:1867 same_time() (via generator.c quick_check_ok()).
pub(crate) fn system_time_within_window(
    a: SystemTime,
    b: SystemTime,
    window: ModifyWindow,
) -> bool {
    // Extract whole seconds and the POSIX nanosecond remainder, exactly as
    // upstream compares `st_mtim` (`time_t` seconds plus `tv_nsec`). The
    // nanoseconds only matter for a negative window; same_time() ignores them
    // for the zero/positive cases.
    let (a_sec, a_nsec) = unix_sec_nsec(a);
    let (b_sec, b_nsec) = unix_sec_nsec(b);
    window.same_time(a_sec, a_nsec, b_sec, b_nsec)
}

/// Compares two local files for content equality under `--checksum`.
///
/// upstream: generator.c:quick_check_ok() compares `file_checksum()` sums of
/// both sides; this hashes both in parallel through the shared checksum
/// service. Files of different sizes differ without being read.
pub(crate) fn files_checksum_match(
    source: &Path,
    destination: &Path,
    algorithm: SignatureAlgorithm,
) -> io::Result<bool> {
    let len = fs::metadata(source)?.len();
    if fs::metadata(destination)?.len() != len {
        return Ok(false);
    }
    Ok(pair_checksums_match(source, destination, len, algorithm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::Duration;

    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;
    use tempfile::TempDir;
    use test_support::create_tempdir;

    /// Writes source and destination files with the given content, aligns
    /// their mtimes, and returns paths and metadata for building a
    /// [`CopyComparison`].
    fn setup_matched_mtime_files(
        source_content: &[u8],
        dest_content: &[u8],
    ) -> (TempDir, PathBuf, PathBuf, fs::Metadata, fs::Metadata) {
        let temp = create_tempdir();
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("dest.txt");

        fs::write(&source, source_content).expect("write source");
        fs::write(&destination, dest_content).expect("write destination");

        let source_meta = fs::metadata(&source).expect("source metadata");
        let mtime = FileTime::from_system_time(source_meta.modified().expect("source mtime"));
        set_file_mtime(&destination, mtime).expect("set destination mtime");

        let dest_meta = fs::metadata(&destination).expect("dest metadata");
        (temp, source, destination, source_meta, dest_meta)
    }

    /// Creates two files with explicit timestamps for `destination_is_newer` tests.
    fn setup_timed_files(
        source_time: FileTime,
        dest_time: FileTime,
    ) -> (TempDir, fs::Metadata, fs::Metadata) {
        let temp = create_tempdir();
        let source = temp.path().join("source.txt");
        let dest = temp.path().join("dest.txt");
        fs::write(&source, b"s").expect("write");
        fs::write(&dest, b"d").expect("write");

        set_file_mtime(&source, source_time).expect("set");
        set_file_mtime(&dest, dest_time).expect("set");

        let src_meta = fs::metadata(&source).expect("meta");
        let dst_meta = fs::metadata(&dest).expect("meta");
        (temp, src_meta, dst_meta)
    }

    /// Returns the default checksum algorithm used across comparison tests.
    fn default_checksum_algorithm() -> SignatureAlgorithm {
        SignatureAlgorithm::Xxh3_128 { seed: 0 }
    }

    /// The local copy's delta basis opens beneath the pinned destination, as
    /// upstream's receiver opens it by a relative name
    /// (receiver.c:1225-1230). After the destination is swapped for a symlink
    /// to a directory without the file, a by-path open finds nothing.
    #[cfg(unix)]
    #[test]
    fn build_delta_signature_reads_the_pinned_destination_after_a_swap() {
        struct PinGuard;
        impl Drop for PinGuard {
            fn drop(&mut self) {
                fast_io::confinement::clear_destination_root();
            }
        }
        let temp = create_tempdir();
        let base = fs::canonicalize(temp.path()).expect("canonicalize");
        let dest = base.join("dest");
        fs::create_dir(&dest).expect("mkdir dest");
        fs::create_dir(base.join("outside")).expect("mkdir outside");
        fs::write(dest.join("data.bin"), vec![7u8; 16384]).expect("write basis");
        let metadata = fs::metadata(dest.join("data.bin")).expect("metadata");
        let anchor = fast_io::operator_open_destination(&dest).expect("walk dest");
        fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dest");
        let _guard = PinGuard;
        fs::rename(&dest, base.join("entered")).expect("move dest aside");
        std::os::unix::fs::symlink(base.join("outside"), &dest).expect("plant symlink");

        let index = build_delta_signature(
            &dest.join("data.bin"),
            &fast_io::EntryMetadata::from(metadata),
            None,
            default_checksum_algorithm(),
            block_sum_length(false),
        )
        .expect("the pinned basis opens")
        .expect("index");

        assert!(index.block_count() > 0);
    }

    #[test]
    fn build_delta_signature_honours_block_size_override() {
        let temp = create_tempdir();
        let path = temp.path().join("data.bin");
        let mut file = fs::File::create(&path).expect("create file");
        file.write_all(&vec![0u8; 16384]).expect("write data");
        drop(file);

        let metadata = fs::metadata(&path).expect("metadata");
        let override_size = NonZeroU32::new(2048).unwrap();
        let index = build_delta_signature(
            &path,
            &fast_io::EntryMetadata::from(metadata),
            Some(override_size),
            default_checksum_algorithm(),
            block_sum_length(false),
        )
        .expect("signature")
        .expect("index");

        assert_eq!(index.block_length(), override_size.get() as usize);
    }

    /// The basis block sums must be computed with the negotiated `xfer_sum`
    /// (seed included), capped at its digest width, or the delta matches
    /// against a different hash than upstream's local child would use.
    #[test]
    fn build_delta_signature_hashes_blocks_with_the_selected_algorithm() {
        use checksums::strong::Md5Seed;

        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().join("basis.bin");
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&path, &data).expect("write basis");
        let metadata = fast_io::EntryMetadata::from(fs::metadata(&path).expect("metadata"));

        for algorithm in [
            SignatureAlgorithm::Xxh3_128 { seed: 7 },
            SignatureAlgorithm::Xxh3 { seed: 7 },
            SignatureAlgorithm::Md5 {
                seed_config: Md5Seed::proper(7),
            },
            SignatureAlgorithm::Md4,
        ] {
            let index =
                build_delta_signature(&path, &metadata, None, algorithm, block_sum_length(true))
                    .expect("signature")
                    .expect("index");
            let strong_len = index.strong_length();
            assert_eq!(strong_len, algorithm.digest_len().min(16), "{algorithm:?}");
            let first_block = &data[..index.block_length()];
            assert_eq!(
                index.block(0).strong(),
                algorithm
                    .compute_truncated(first_block, strong_len)
                    .as_slice(),
                "{algorithm:?}"
            );
        }
    }

    /// A first pass sizes the strong sum like upstream's `sum_sizes_sqroot()`
    /// from `SHORT_SUM_LENGTH` (2 bytes for this file, as 3.5.1 prints
    /// `s2length=2`); the phase-2 resend uses the full 16.
    #[test]
    fn first_pass_signature_uses_short_sums() {
        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().join("basis.bin");
        let data: Vec<u8> = (0..2100u32).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&path, &data).expect("write basis");
        let metadata = fast_io::EntryMetadata::from(fs::metadata(&path).expect("metadata"));
        let algorithm = default_checksum_algorithm();

        let short =
            build_delta_signature(&path, &metadata, None, algorithm, block_sum_length(false))
                .expect("signature")
                .expect("index");
        assert_eq!(short.strong_length(), 2);
        let block = &data[..short.block_length()];
        assert_eq!(
            short.block(0).strong(),
            algorithm.compute_truncated(block, 2).as_slice()
        );

        let full = build_delta_signature(&path, &metadata, None, algorithm, block_sum_length(true))
            .expect("signature")
            .expect("index");
        assert_eq!(full.strong_length(), 16);
    }

    #[test]
    fn should_skip_copy_rewrites_with_checksum_when_metadata_matches_but_content_differs() {
        let (_temp, source, destination, source_meta, dest_meta) =
            setup_matched_mtime_files(b"fresh", b"stale");

        let comparison = CopyComparison {
            source_path: &source,
            source: &source_meta,
            destination_path: &destination,
            destination: &fast_io::EntryMetadata::from(dest_meta),
            size_only: false,
            ignore_times: false,
            checksum: true,
            checksum_algorithm: default_checksum_algorithm(),
            modify_window: ModifyWindow::ZERO,
            prefetched_match: None,
        };

        assert!(!should_skip_copy(comparison));
    }

    #[test]
    fn should_skip_copy_accepts_identical_content_with_identical_timestamps() {
        let (_temp, source, destination, source_meta, dest_meta) =
            setup_matched_mtime_files(b"fresh", b"fresh");

        let comparison = CopyComparison {
            source_path: &source,
            source: &source_meta,
            destination_path: &destination,
            destination: &fast_io::EntryMetadata::from(dest_meta),
            size_only: false,
            ignore_times: false,
            checksum: false,
            checksum_algorithm: default_checksum_algorithm(),
            modify_window: ModifyWindow::ZERO,
            prefetched_match: None,
        };

        assert!(should_skip_copy(comparison));
    }

    #[test]
    fn system_time_within_zero_window_ignores_subsecond_difference() {
        // upstream: generator.c:quick_check_ok() -> same_time() reduces to
        // `f1_sec == f2_sec` when modify_window == 0, so a destination written
        // without `-t` that lands in the same second as the source (but with a
        // different fractional part) is still treated as up-to-date. Without
        // this the quick check would re-transfer a content-identical file on
        // every run, which surfaced as a missing `is uptodate` notice for an
        // already-hardlinked alias under `-vvH`.
        let base = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 100_000_000);
        let same_second = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 900_000_000);
        assert!(system_time_within_window(
            base,
            same_second,
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn system_time_within_zero_window_separates_whole_second_difference() {
        // A one-second difference must still be observed at zero window so a
        // genuinely newer source is not skipped.
        let earlier = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 900_000_000);
        let next_second = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_001, 0);
        assert!(!system_time_within_window(
            earlier,
            next_second,
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn system_time_window_is_symmetric_on_whole_seconds() {
        // WHY: upstream util1.c:1867 same_time() treats two mtimes as equal when
        // their whole-second delta is within `--modify-window`, and the window is
        // SYMMETRIC (|a_sec - b_sec| <= window) regardless of which side is newer.
        // A window of 2 must treat mtimes exactly 2s apart as the same file in
        // BOTH directions, so the quick check does not needlessly re-transfer a
        // content-identical file. This is the divergence being fixed: the previous
        // implementation compared full-resolution durations, so a source at .0s and
        // a destination at +2.9s (whole-second delta 2, within window) was wrongly
        // seen as 2.9s apart and re-transferred.
        let window = ModifyWindow::from_secs(2);
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let plus_two = base + Duration::from_secs(2);
        let minus_two = base - Duration::from_secs(2);

        assert!(system_time_within_window(base, plus_two, window));
        assert!(system_time_within_window(plus_two, base, window));
        assert!(system_time_within_window(base, minus_two, window));
        assert!(system_time_within_window(minus_two, base, window));

        // Sub-second parts must not tip a within-window pair over the edge:
        // upstream ignores nanoseconds for the window check (util1.c:1873). Source
        // at .0s vs destination at +2.9s is a whole-second delta of 2 -> same.
        let base_frac = base + Duration::from_millis(0);
        let plus_two_frac = base + Duration::new(2, 900_000_000);
        assert!(system_time_within_window(base_frac, plus_two_frac, window));
    }

    #[test]
    fn system_time_window_three_seconds_apart_differ_at_window_two() {
        // WHY: with `--modify-window=2`, a whole-second delta of 3 exceeds the
        // tolerance, so upstream same_time() returns 0 (different) and the file
        // must be re-transferred. Guards against an off-by-one that would swallow
        // a genuinely stale destination.
        let window = ModifyWindow::from_secs(2);
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let plus_three = base + Duration::from_secs(3);

        assert!(!system_time_within_window(base, plus_three, window));
        assert!(!system_time_within_window(plus_three, base, window));
    }

    #[test]
    fn system_time_zero_window_one_second_apart_differ() {
        // WHY: `--modify-window=0` requires exact whole-second equality
        // (same_time() reduces to `f1_sec == f2_sec`), so mtimes one second apart
        // are different and the destination is re-transferred.
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let plus_one = base + Duration::from_secs(1);

        assert!(!system_time_within_window(
            base,
            plus_one,
            ModifyWindow::ZERO
        ));
        assert!(!system_time_within_window(
            plus_one,
            base,
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn system_time_negative_window_requires_nanosecond_exactness() {
        // WHY: upstream util1.c:1871-1872 - a negative `modify_window` compares the
        // nanosecond component too (`f1_sec == f2_sec && f1_nsec == f2_nsec`).
        // Two mtimes in the same second but a different fraction are therefore
        // DIFFERENT and the local copy must proceed, whereas any non-negative
        // window ignores the sub-second drift and treats them as equal.
        let exact = ModifyWindow::from_secs(-1);
        let base = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 100_000_000);
        let same_second = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 900_000_000);

        assert!(!system_time_within_window(base, same_second, exact));
        assert!(!system_time_within_window(same_second, base, exact));
        // Identical instants still match under the nsec-exact window.
        assert!(system_time_within_window(base, base, exact));
        // A zero window ignores the same sub-second drift and treats them equal.
        assert!(system_time_within_window(
            base,
            same_second,
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn should_skip_copy_size_only_wins_over_ignore_times() {
        // Upstream: generator.c:quick_check_ok() checks size_only before
        // ignore_times. When both are set and sizes match, size_only wins.
        let (_temp, source, destination, source_meta, dest_meta) =
            setup_matched_mtime_files(b"fresh", b"stale");

        let comparison = CopyComparison {
            source_path: &source,
            source: &source_meta,
            destination_path: &destination,
            destination: &fast_io::EntryMetadata::from(dest_meta),
            size_only: true,
            ignore_times: true,
            checksum: false,
            checksum_algorithm: default_checksum_algorithm(),
            modify_window: ModifyWindow::ZERO,
            prefetched_match: None,
        };

        assert!(should_skip_copy(comparison));
    }

    #[cfg(unix)]
    #[test]
    fn destination_is_not_newer_when_dest_is_symlink_over_regular_source() {
        // upstream: generator.c:2579 requires `stype == ftype` for the --update
        // skip. A newer destination SYMLINK must never cause a regular-file
        // source to be skipped, because a file-format difference is always
        // important enough to update. This is the exact `update` testsuite
        // assertion "-u skipped a source file over a newer destination symlink".
        let temp = create_tempdir();
        let source = temp.path().join("foo");
        let destination = temp.path().join("foo_link");
        fs::write(&source, b"regular source file\n").expect("write source");
        std::os::unix::fs::symlink("/should/not/exist", &destination)
            .expect("create dangling symlink");

        // Make the symlink strictly newer than the source.
        let src_time = FileTime::from_unix_time(1_700_000_000, 0);
        let newer = FileTime::from_unix_time(1_700_000_100, 0);
        set_file_mtime(&source, src_time).expect("set source mtime");
        ::test_support::file_times::set_symlink_file_times(&destination, newer, newer)
            .expect("set symlink mtime");

        let src_meta = fs::metadata(&source).expect("source metadata");
        let dst_meta = fs::symlink_metadata(&destination).expect("dest lstat");
        assert!(dst_meta.file_type().is_symlink());

        // Even though the symlink is newer, the type mismatch forces an update.
        assert!(!destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn destination_is_not_newer_when_dest_subsecond_newer_same_second() {
        // WHY: upstream generator.c:2580 gates the `--update` skip on
        // `file->modtime - sx.st.st_mtime < modify_window`, where both operands
        // are whole-second `time_t` values. A destination that is newer only in
        // its fractional second (same whole second as the source) collapses to a
        // zero-second delta, so at the default zero window it is NOT "newer" and
        // `--update` must not skip it. The generator then falls through to the
        // quick check, whose same_time() (util1.c:1867) also compares seconds and
        // reports the file unchanged -> itemized `.f`.
        //
        // This is the exclude testsuite `same-newness` case: up1/up2 are touched
        // together and may land a few nanoseconds apart. Comparing at nanosecond
        // precision (the old behaviour) wrongly emitted `same-newness is newer`.
        let src = FileTime::from_unix_time(1_700_000_000, 100_000_000);
        let dst_newer = FileTime::from_unix_time(1_700_000_000, 900_000_000);
        let (_temp, src_meta, dst_meta) = setup_timed_files(src, dst_newer);

        assert!(!destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn destination_is_newer_when_dest_is_strictly_newer_no_window() {
        let older = FileTime::from_unix_time(1_700_000_000, 0);
        let newer = FileTime::from_unix_time(1_700_000_005, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(older, newer);

        assert!(destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn destination_is_not_newer_when_source_is_newer() {
        let older = FileTime::from_unix_time(1_700_000_000, 0);
        let newer = FileTime::from_unix_time(1_700_000_005, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(newer, older);

        assert!(!destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn destination_is_not_newer_when_timestamps_equal() {
        let same = FileTime::from_unix_time(1_700_000_000, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(same, same);

        assert!(!destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::ZERO
        ));
    }

    #[test]
    fn destination_is_newer_when_dest_slightly_newer_within_window() {
        let older = FileTime::from_unix_time(1_700_000_000, 0);
        let slightly_newer = FileTime::from_unix_time(1_700_000_000, 500_000_000);
        let (_temp, src_meta, dst_meta) = setup_timed_files(older, slightly_newer);

        // upstream: whole-second delta source - dest = 0 < window(1) -> skip
        // (within window; the sub-second part is ignored by time_t comparison).
        assert!(destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::from_secs(1)
        ));
    }

    #[test]
    fn destination_is_newer_when_dest_far_newer_with_window() {
        let older = FileTime::from_unix_time(1_700_000_000, 0);
        let much_newer = FileTime::from_unix_time(1_700_000_005, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(older, much_newer);

        // upstream: source - dest = -5 < 1 -> skip (dest is newer)
        assert!(destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::from_secs(1)
        ));
    }

    #[test]
    fn destination_is_newer_at_exact_window_boundary_dest_ahead() {
        let older = FileTime::from_unix_time(1_700_000_000, 0);
        let exactly_at_boundary = FileTime::from_unix_time(1_700_000_002, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(older, exactly_at_boundary);

        // upstream: source - dest = -2 < 2 -> skip (dest is newer)
        assert!(destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::from_secs(2)
        ));
    }

    #[test]
    fn destination_is_newer_when_equal_with_nonzero_window() {
        let same = FileTime::from_unix_time(1_700_000_000, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(same, same);

        // upstream: source - dest = 0 < 2 -> skip (within window, equal)
        assert!(destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::from_secs(2)
        ));
    }

    #[test]
    fn destination_is_newer_when_source_slightly_newer_within_window() {
        let older = FileTime::from_unix_time(1_700_000_000, 0);
        let slightly_newer = FileTime::from_unix_time(1_700_000_001, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(slightly_newer, older);

        // upstream: source - dest = 1 < 2 -> skip (within window)
        assert!(destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::from_secs(2)
        ));
    }

    #[test]
    fn destination_is_not_newer_when_source_at_exact_window_boundary() {
        let older = FileTime::from_unix_time(1_700_000_000, 0);
        let exactly_at_boundary = FileTime::from_unix_time(1_700_000_002, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(exactly_at_boundary, older);

        // upstream: source - dest = 2, NOT < 2 -> don't skip (source definitively newer)
        assert!(!destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::from_secs(2)
        ));
    }

    #[test]
    fn destination_is_not_newer_when_source_beyond_window() {
        let older = FileTime::from_unix_time(1_700_000_000, 0);
        let much_newer = FileTime::from_unix_time(1_700_000_005, 0);
        let (_temp, src_meta, dst_meta) = setup_timed_files(much_newer, older);

        // upstream: source - dest = 5, NOT < 2 -> don't skip (source definitively newer)
        assert!(!destination_is_newer(
            &src_meta,
            &fast_io::EntryMetadata::from(dst_meta),
            ModifyWindow::from_secs(2)
        ));
    }
}
