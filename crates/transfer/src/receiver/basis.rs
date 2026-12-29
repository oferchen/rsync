//! Basis file search and signature generation.
//!
//! Implements the search strategy for finding a suitable basis file for delta
//! transfer (exact match, reference directories, fuzzy matching) and generates
//! the file signature used by the sender to compute deltas.

use std::fs;
use std::num::{NonZeroU8, NonZeroU32};
use std::path::PathBuf;
use std::sync::OnceLock;

use engine::delta::{SignatureLayout, SignatureLayoutParams, calculate_signature_layout};
use engine::fuzzy::{FuzzyMatcher, trace_fuzzy_basis_selected};
use engine::signature::{
    FileSignature, PARALLEL_THRESHOLD_BYTES, SignatureAlgorithm, SignatureError,
    generate_file_signature, generate_file_signature_windowed,
};
use protocol::ProtocolVersion;

use crate::config::ReferenceDirectory;
use crate::constants::MAX_MAP_SIZE;

/// Result of searching for a basis file via [`find_basis_file_with_config`].
///
/// Contains both the generated signature and the path to the basis file
/// that was used. When no basis is found, both fields are `None`; use
/// [`is_empty`](Self::is_empty) to check.
#[derive(Debug)]
pub struct BasisFileResult {
    /// The generated signature (None if no basis found).
    pub signature: Option<FileSignature>,
    /// Path to the basis file used (None if no basis found).
    pub basis_path: Option<PathBuf>,
    /// Which basis the generator selected, sent to the sender as the
    /// `fnamecmp_type` byte behind `ITEM_BASIS_TYPE_FOLLOWS`.
    ///
    /// [`protocol::FnameCmpType::Fname`] for the ordinary destination basis (no wire byte),
    /// `FnameCmpType::BasisDir(j)` (`FNAMECMP_BASIS_DIR_LOW + j`) when the basis
    /// came from reference dir `j` (`--compare-dest`/`--copy-dest`/`--link-dest`)
    /// while the destination was absent (upstream: generator.c:1196),
    /// [`protocol::FnameCmpType::PartialDir`] (`0x81`) when the basis was recovered
    /// from `--partial-dir` on a resume (upstream: generator.c:2173-2179,2289),
    /// [`protocol::FnameCmpType::Backup`] (`0x82`) when `--inplace --backup`
    /// selected the freshly written pre-image copy as the basis (upstream:
    /// generator.c:2806-2825), and
    /// `FnameCmpType::Fuzzy(i)` (`FNAMECMP_FUZZY + i`) for a `--fuzzy` match, where
    /// `i` is 0 for the destination directory and `k + 1` for reference dir `k`
    /// (upstream: generator.c:937,984,2879).
    pub fnamecmp_type: protocol::FnameCmpType,
    /// The alternate-basis name sent as an `ITEM_XNAME_FOLLOWS` vstring, present
    /// only for a fuzzy match. Upstream sends `fuzzy_file->basename` - the bare
    /// basename, resolved by the receiver relative to the target's directory
    /// (upstream: generator.c:2388, receiver.c:919-922).
    pub xname: Option<Vec<u8>>,
    /// The `INFO_GTE(BACKUP, 1)` "backed up X to Y" notice for the
    /// `--inplace --backup` delta-path pre-image copy made while selecting the
    /// basis (`fnamecmp_type == FNAMECMP_BACKUP`). The caller emits it on the
    /// session thread, whose thread-local verbosity is actually seeded - a
    /// rayon signature worker's is not (upstream: generator.c:2930-2932).
    pub backup_notice: Option<crate::pipeline::messages::BackupNotice>,
    /// Why the destination file or the partial-dir file, which exists, could
    /// not be opened as the basis. The file is then requested whole
    /// (`signature` is `None`) and no reference directory or fuzzy candidate
    /// stands in for it. The caller reports it on the session thread, for the
    /// same reason as `backup_notice`.
    ///
    /// upstream: generator.c:2789-2803 - `failed to open %s, continuing`, then
    /// `statret = real_ret = -1` and `write_sum_head(f_out, NULL)` (:2905).
    pub open_failure: Option<std::io::Error>,
}

impl BasisFileResult {
    /// Empty result when no basis file is found.
    pub(super) const EMPTY: Self = Self {
        signature: None,
        basis_path: None,
        fnamecmp_type: protocol::FnameCmpType::Fname,
        xname: None,
        backup_notice: None,
        open_failure: None,
    };

    /// Returns true if no basis file was found.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.signature.is_none()
    }
}

/// Configuration for basis file search and signature generation.
///
/// Passed to [`find_basis_file_with_config`] to control where to look for
/// a basis file (exact match, reference directories, fuzzy match) and how
/// to generate its signature (protocol version, checksum algorithm, length).
#[derive(Debug)]
pub struct BasisFileConfig<'a> {
    /// Wire file index of the entry being requested.
    ///
    /// Diagnostic only: it names the file in the generator's `generating and
    /// sending sums for %d` trace and never affects the signature or the wire.
    ///
    /// upstream: generator.c:2832-2833.
    pub ndx: i32,
    /// Target file path in destination.
    pub file_path: &'a std::path::Path,
    /// Destination directory base.
    pub dest_dir: &'a std::path::Path,
    /// Relative path from destination root.
    pub relative_path: &'a std::path::Path,
    /// Destination sandbox the exact basis opens beneath, when held.
    #[cfg(unix)]
    pub sandbox: Option<&'a fast_io::DirSandbox>,
    /// Expected size of the target file.
    pub target_size: u64,
    /// Target file modification time in whole seconds since the Unix epoch,
    /// used for the fuzzy size/modtime fast-path. upstream: generator.c:934.
    pub target_mtime: i64,
    /// Fuzzy matching level (0=off, 1=dest dir, 2=dest+reference dirs).
    ///
    /// Upstream: `options.c:805` - `fuzzy_basis` controls how many directory
    /// sources are searched. Level 1 searches only the destination directory.
    /// Level 2 also searches reference directories (`--compare-dest`,
    /// `--copy-dest`, `--link-dest`).
    pub fuzzy_level: u8,
    /// List of reference directories to check.
    pub reference_directories: &'a [ReferenceDirectory],
    /// `--partial-dir` directory, when set. On a resume where the destination
    /// is absent, the generator falls back to a same-named regular file inside
    /// this directory as the delta basis (`FNAMECMP_PARTIAL_DIR`).
    ///
    /// Upstream: `generator.c:2649-2655` - `partialptr = partial_dir_fname(fname)`.
    pub partial_dir: Option<&'a std::path::Path>,
    /// Protocol version for signature generation.
    pub protocol: ProtocolVersion,
    /// Checksum truncation length.
    pub checksum_length: NonZeroU8,
    /// Algorithm for strong checksums.
    pub checksum_algorithm: engine::signature::SignatureAlgorithm,
    /// When true, skip basis file search entirely (upstream `--whole-file`).
    pub whole_file: bool,
    /// Mutually negotiated compatibility flags. Only the private
    /// [`protocol::CompatibilityFlags::CONSECUTIVE_MATCH`] bit is consulted
    /// here, to decide whether the per-block strong-sum length is halved (see
    /// [`protocol::effective_s2length`]). `None` (local copy / no negotiation)
    /// leaves the strong sum at full length, byte-identical to upstream.
    pub compat_flags: Option<protocol::CompatibilityFlags>,
    /// Fixed delta block length from `-B` / `--block-size`, when the operator
    /// set one. `None` selects the square-root heuristic.
    ///
    /// upstream: generator.c:811-812 - `if (block_size) blength = block_size;`
    /// inside `sum_sizes_sqroot()`, the one point where the option displaces
    /// the heuristic. The receiving side owns it: the generator sizes the
    /// blocks it checksums, so the sender never consults the value.
    pub block_size: Option<NonZeroU32>,
    /// `--inplace --backup` delta-path backup inputs. `Some` exactly when
    /// upstream's `inplace && make_backups > 0` holds (generator.c:2806) - the
    /// caller passes `None` on the redo pass, mirroring the
    /// `make_backups = -make_backups` negation at generator.c:3149, and on
    /// paths upstream never takes to that branch (`--only-write-batch` has
    /// `do_xfers == 0`, generator.c:2759).
    ///
    /// When set and the exact destination basis opens (`FNAMECMP_FNAME`), the
    /// pre-image is copied to the backup path RIGHT HERE and the backup - not
    /// the destination - is selected as the delta basis, tagged
    /// [`protocol::FnameCmpType::Backup`] (generator.c:2806-2825). The tag
    /// clears the sender's `updating_basis_file` (sender.c:688-689), letting
    /// it match blocks in any order because matched data is later read from
    /// the pristine copy while the destination is overwritten in place.
    pub inplace_backup: Option<InplaceBackupSpec<'a>>,
}

/// Inputs for the `--inplace --backup` delta-path pre-image copy: the backup
/// naming configuration plus the sandbox environment the copy is confined by.
///
/// Constructed only inside the crate (the fields feed
/// `crate::disk_commit::make_backup_copy`, whose environment type is
/// crate-private); external callers of [`find_basis_file_with_config`] pass
/// `None`.
#[derive(Clone, Copy)]
pub struct InplaceBackupSpec<'a> {
    /// `--backup` / `--backup-dir` / `--suffix` naming inputs.
    pub(crate) backup_config: &'a crate::disk_commit::BackupConfig,
    /// Sandbox anchoring for the copy and any `--backup-dir` parents it makes.
    pub(crate) env: crate::disk_commit::BackupEnv<'a>,
}

impl<'a> InplaceBackupSpec<'a> {
    /// Bundles the backup naming config with its sandbox environment.
    pub(crate) fn new(
        backup_config: &'a crate::disk_commit::BackupConfig,
        env: crate::disk_commit::BackupEnv<'a>,
    ) -> Self {
        Self { backup_config, env }
    }
}

impl std::fmt::Debug for InplaceBackupSpec<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InplaceBackupSpec")
            .field("backup_config", &self.backup_config)
            .finish_non_exhaustive()
    }
}

/// Configuration for generating a signature from a basis file.
///
/// This parameter object encapsulates the signature-related configuration
/// needed to generate a file signature, reducing parameter count and improving
/// maintainability.
#[derive(Debug, Clone, Copy)]
struct SignatureGenerationConfig<'a> {
    /// Wire file index, named by the `generating and sending sums for %d`
    /// trace. upstream: generator.c:2832-2833.
    ndx: i32,
    /// Flist-relative name of the target, the spelling upstream's `gen mapped`
    /// trace prints (upstream works in `fnamecmp`, relative to the destination
    /// root it chdir'd into). upstream: generator.c:2827-2830.
    relative_name: &'a std::path::Path,
    /// Protocol version for signature layout calculation.
    protocol: ProtocolVersion,
    /// Checksum truncation length.
    checksum_length: NonZeroU8,
    /// Algorithm for strong checksums.
    checksum_algorithm: engine::signature::SignatureAlgorithm,
    /// Mutually negotiated compatibility flags (see [`BasisFileConfig::compat_flags`]).
    compat_flags: Option<protocol::CompatibilityFlags>,
    /// Fixed delta block length (see [`BasisFileConfig::block_size`]).
    block_size: Option<NonZeroU32>,
}

impl<'a> SignatureGenerationConfig<'a> {
    /// Extracts signature generation config from a BasisFileConfig.
    fn from_basis_config(config: &BasisFileConfig<'a>) -> Self {
        Self {
            ndx: config.ndx,
            relative_name: config.relative_path,
            protocol: config.protocol,
            checksum_length: config.checksum_length,
            checksum_algorithm: config.checksum_algorithm,
            compat_flags: config.compat_flags,
            block_size: config.block_size,
        }
    }
}

/// Tries to find a basis file in the reference directories.
///
/// Iterates through reference directories in order, checking if the relative
/// path exists in each one. Returns the first match found along with its index
/// `j` in `reference_directories` - the upstream `basis_dir[j]` slot the match
/// came from, which becomes the `FNAMECMP_BASIS_DIR_LOW + j` wire tag. The basis
/// open goes through [`fast_io::open_basis_nofollow`], which follows directory
/// symlinks (so `--copy-dirlinks` continues to work) but refuses to follow
/// a symlinked leaf component, mirroring upstream `syscall.c:1297`
/// (`do_open_at`).
///
/// # Upstream Reference
///
/// - `generator.c:1399-1421` - `try_dests_reg()` scans `basis_dir[j]` in order;
///   the first existing regular file sets `best_match = j` (match_level 1).
/// - `generator.c:1505` - `return FNAMECMP_BASIS_DIR_LOW + j` when the file
///   exists in the reference dir but its content differs (match_level 1).
/// - `syscall.c:1297` (`do_open_at`) - dirname/basename split with
///   `O_NOFOLLOW` on the basename.
pub(super) fn try_reference_directories(
    relative_path: &std::path::Path,
    reference_directories: &[ReferenceDirectory],
) -> Option<(fs::File, u64, PathBuf, usize)> {
    for (index, ref_dir) in reference_directories.iter().enumerate() {
        let candidate = ref_dir.path.join(relative_path);
        if let Ok(file) = fast_io::open_basis_nofollow(&candidate)
            && let Ok(meta) = file.metadata()
            && meta.is_file()
        {
            return Some((file, meta.len(), candidate, index));
        }
    }
    None
}

/// Maps a reference-directory index `j` to its `FNAMECMP_BASIS_DIR_LOW + j` wire
/// tag. Upstream stores at most `MAX_BASIS_DIRS` (20) alt-dest directories and
/// the basis-type byte spans `0x00..=0x7F` (`FNAMECMP_BASIS_DIR_HIGH`), so any
/// realistic index fits. A pathological index beyond the range degrades to
/// `FNAMECMP_FNAME` (no wire byte): the basis is still reconstructed in-process
/// from `basis_path`, so only the wire advertisement is affected.
///
/// upstream: rsync.h `FNAMECMP_BASIS_DIR_LOW`/`FNAMECMP_BASIS_DIR_HIGH`,
/// generator.c:1505.
fn basis_dir_fnamecmp_type(index: usize) -> protocol::FnameCmpType {
    match u8::try_from(index) {
        Ok(byte) if byte <= protocol::FnameCmpType::BASIS_DIR_HIGH => {
            protocol::FnameCmpType::BasisDir(byte)
        }
        _ => protocol::FnameCmpType::Fname,
    }
}

/// Opens a basis file and returns it with metadata.
///
/// Returns the file handle, size, and path if successful. The open is
/// routed through [`fast_io::open_basis_nofollow`] so a symlinked
/// basename is refused (`ELOOP`), matching upstream's `do_open_at()`
/// receiver-side defence against pre-planted leaf symlinks while still
/// honouring `--copy-dirlinks` directory symlinks at every intermediate
/// component.
fn try_open_file(path: &std::path::Path) -> Option<(fs::File, u64, PathBuf)> {
    let file = fast_io::open_basis_nofollow(path).ok()?;
    let size = file.metadata().ok()?.len();
    Some((file, size, path.to_path_buf()))
}

/// Opens the exact destination basis, anchored beneath the destination
/// sandbox when one is held so a swapped parent cannot select a file outside
/// the tree.
///
/// upstream: syscall.c:4416-4433 held_dfd_for() + do_open_atfd()
fn open_dest_basis(config: &BasisFileConfig<'_>) -> std::io::Result<(fs::File, u64, PathBuf)> {
    #[cfg(unix)]
    let file = fast_io::open_basis_via_sandbox_or_fallback(
        config.sandbox,
        config.dest_dir,
        config.relative_path,
        config.file_path,
    )?;
    #[cfg(not(unix))]
    let file = fast_io::open_basis_nofollow(config.file_path)?;
    let size = file.metadata()?.len();
    Ok((file, size, config.file_path.to_path_buf()))
}

/// Whether a failed `open_dest_basis` left a regular destination file
/// standing, which is upstream's `statret == 0` at the failing open.
///
/// A missing destination is the common case and costs nothing here; any other
/// errno is settled by one `lstat`.
///
/// upstream: generator.c:2595-2623 (only a regular file keeps `statret == 0`),
/// :2789 (the open of `fnamecmp`)
fn destination_file_stands(config: &BasisFileConfig<'_>, error: &std::io::Error) -> bool {
    error.kind() != std::io::ErrorKind::NotFound
        && fast_io::destination_at::symlink_metadata(config.file_path)
            .is_ok_and(|meta| meta.is_file())
}

/// A fuzzy basis the generator selected, ready to be signed and advertised.
struct FuzzyBasis {
    /// The opened basis file, its size, and path (for signature generation).
    file: fs::File,
    size: u64,
    path: PathBuf,
    /// The `fnamecmp_type` to advertise on the wire; `Fuzzy(i)` for a fuzzy
    /// basis, where `i` names the dest dir (0) or reference dir `k` (`k + 1`).
    /// upstream: generator.c:937,984.
    fnamecmp_type: protocol::FnameCmpType,
    /// The `ITEM_XNAME_FOLLOWS` basename, always present for a fuzzy basis
    /// (upstream: generator.c:2388 `fuzzy_file->basename`).
    xname: Option<Vec<u8>>,
}

/// Attempts fuzzy matching to find a similar basis file.
///
/// For level 1, searches only the destination directory. For level 2,
/// also searches reference directories (`--compare-dest`, `--copy-dest`,
/// `--link-dest`) by passing them as fuzzy basis dirs to the matcher.
///
/// A match found in the destination directory is advertised as
/// `FnameCmpType::Fuzzy(0)` (`0x83`); a match sourced from a level-2 reference
/// directory `k` is advertised as `FnameCmpType::Fuzzy(k + 1)`
/// (`FNAMECMP_FUZZY + i`, where the dest dir is fuzzy-index 0 and reference dir
/// `k` is fuzzy-index `k + 1`). Either carries the basis basename as the
/// `ITEM_XNAME_FOLLOWS` vstring, byte-for-byte with upstream. The reference-dir
/// index is recovered by mapping the matched file's parent directory back to the
/// original `reference_directories` slot, so it names the peer's `basis_dir[]`
/// entry even when earlier reference dirs did not exist on disk. The basis is
/// reconstructed in-process from `basis_path`, so the tag only affects the wire
/// advertisement, never correctness.
///
/// # Upstream Reference
///
/// - `generator.c:942,984` - `find_fuzzy()`; `*fnamecmp_type_ptr = FNAMECMP_FUZZY + i`
/// - `generator.c:2879-2882` - `ITEM_XNAME_FOLLOWS` + `fuzzy_file->basename`
/// - `options.c:2451` - `fuzzy_basis = basis_dir_cnt + 1` for level 2
fn try_fuzzy_match(
    relative_path: &std::path::Path,
    dest_dir: &std::path::Path,
    target_size: u64,
    target_mtime: i64,
    fuzzy_level: u8,
    reference_directories: &[ReferenceDirectory],
) -> Option<FuzzyBasis> {
    let target_name = relative_path.file_name()?;

    // Build the search directory for reference dirs: join each reference
    // dir base with the target file's parent directory, mirroring upstream
    // generator.c where fuzzy_dirlist[i] = get_dirlist(basis_dir[i-1]/dn).
    let parent_dir = relative_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new(""));
    // Keep the joined path for each reference dir so a match can be mapped back
    // to its original index (upstream fuzzy-index `i` = basis_dir slot + 1),
    // even though non-existent dirs are skipped from the actual search.
    let ref_search_dirs: Vec<PathBuf> = if fuzzy_level >= 2 {
        reference_directories
            .iter()
            .map(|rd| rd.path.join(parent_dir))
            .collect()
    } else {
        Vec::new()
    };
    let basis_dirs: Vec<PathBuf> = ref_search_dirs
        .iter()
        .filter(|p| p.is_dir())
        .cloned()
        .collect();

    let fuzzy_matcher = FuzzyMatcher::with_level(fuzzy_level).with_fuzzy_basis_dirs(basis_dirs);
    let fuzzy_match =
        fuzzy_matcher.find_fuzzy_basis(target_name, dest_dir, target_size, Some(target_mtime))?;
    // upstream: generator.c:2202 - announce the selected fuzzy basis at
    // FUZZY,1 the moment the matcher returns a candidate, before we attempt
    // to open it.
    trace_fuzzy_basis_selected(
        &relative_path.display().to_string(),
        &fast_io::plain_path(&fuzzy_match.path).display().to_string(),
    );
    let (file, size, path) = try_open_file(&fuzzy_match.path)?;

    // Map the matched candidate back to its fuzzy-index and advertise the
    // matching FNAMECMP_FUZZY + i tag with the basis basename as the xname.
    // upstream: generator.c:919/868 iterate dirlist_array[0] (dest dir, index 0)
    // then basis_dir[i-1] (reference dir k -> index k + 1).
    let fnamecmp_type = fuzzy_index(&path, dest_dir, &ref_search_dirs)?;
    let basename = path.file_name().map_or_default(basename_wire_bytes);

    Some(FuzzyBasis {
        file,
        size,
        path,
        fnamecmp_type,
        xname: Some(basename),
    })
}

/// Resolves the `FNAMECMP_FUZZY + i` tag for a fuzzy match at `path`.
///
/// Upstream indexes the fuzzy search over `dirlist_array[0..fuzzy_basis]`: index
/// 0 is the destination directory, index `k + 1` is reference dir `k`
/// (`basis_dir[k]`). The candidate's parent directory is compared against the
/// destination directory and then each reference dir's joined search path (in
/// original order, so a skipped non-existent earlier dir does not shift the
/// index). Returns `None` if the parent matches no known search directory - the
/// caller then falls back to a whole-file transfer rather than emit a wrong tag.
///
/// upstream: generator.c:919,949 (`dirlist_array[i]`), generator.c:937,984
/// (`FNAMECMP_FUZZY + i`).
fn fuzzy_index(
    path: &std::path::Path,
    dest_dir: &std::path::Path,
    ref_search_dirs: &[PathBuf],
) -> Option<protocol::FnameCmpType> {
    let parent = path.parent()?;
    if parent == dest_dir {
        return Some(protocol::FnameCmpType::Fuzzy(0));
    }
    let k = ref_search_dirs.iter().position(|dir| dir == parent)?;
    let offset = u8::try_from(k + 1).ok()?;
    Some(protocol::FnameCmpType::Fuzzy(offset))
}

/// Encodes a basis basename as the raw bytes upstream puts in the xname vstring.
///
/// On Unix the on-disk bytes are used verbatim (`fuzzy_file->basename` is a raw
/// byte string). On other platforms the name is UTF-8 encoded, matching how oc
/// serialises file names elsewhere; the receiver reconstructs from the
/// in-process basis path regardless, so this only affects the wire byte form.
fn basename_wire_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        name.to_string_lossy().into_owned().into_bytes()
    }
}

/// Generates a signature for the given basis file.
///
/// # Arguments
///
/// * `basis_file` - The file to generate a signature for
/// * `basis_size` - The size of the basis file in bytes
/// * `basis_path` - The path to the basis file
/// * `config` - Signature generation configuration
///
/// # Returns
///
/// A `BasisFileResult` containing the signature and path, or empty if generation fails.
fn generate_basis_signature(
    basis_file: fs::File,
    basis_size: u64,
    basis_path: PathBuf,
    fnamecmp_type: protocol::FnameCmpType,
    xname: Option<Vec<u8>>,
    config: SignatureGenerationConfig<'_>,
) -> BasisFileResult {
    // Cap the per-file strong-sum length by the negotiated transfer checksum's
    // digest width. `sum_sizes_sqroot()` clamps s2length to
    // `max_s2length = MIN(SUM_LENGTH, xfer_sum_len)`, so it never exceeds the
    // negotiated digest length. `calculate_signature_layout` applies both halves
    // once the digest width is threaded in: the `SUM_LENGTH` (16) cap plus the
    // `xfer_sum_len` cap from the negotiated algorithm's digest width. For the
    // default 16-byte digests (MD5, MD4, XXH3-128) this is a no-op and the
    // SumHead stays byte-identical to upstream; a short digest (XXH64 / XXH3-64 =
    // 8 bytes) bounds s2length so we never write a zero-padded strong sum wider
    // than the checksum the sender expects. This runs before the private
    // CAP_CONSECUTIVE_MATCH halving below, mirroring upstream's order (cap in
    // sum_sizes_sqroot, then any extension).
    // upstream: generator.c:796 sum_sizes_sqroot() `max_s2length`,
    // checksum.c:250 csum_len_for_type().
    let digest_len =
        NonZeroU8::new(config.checksum_algorithm.digest_len().min(u8::MAX as usize) as u8)
            .expect("negotiated digest length is at least one byte");
    let params = SignatureLayoutParams::new(
        basis_size,
        config.block_size,
        config.protocol,
        config.checksum_length,
    )
    .with_transfer_digest_length(digest_len);

    let layout = match calculate_signature_layout(params) {
        Ok(layout) => layout,
        Err(_) => return BasisFileResult::EMPTY,
    };

    // Iron invariant choke-point: the per-block strong-sum length is shrunk
    // here, and ONLY here, and ONLY when the mutually negotiated compat flags
    // carry the private CAP_CONSECUTIVE_MATCH bit. That bit can only survive the
    // negotiation AND when both peers are oc and both opted in, in which case
    // the sender applies seq_matches=2 gating to compensate for the shorter
    // checksum. Against any upstream peer, or without the opt-in, the mutual bit
    // is absent and `effective_s2length` returns the full length verbatim,
    // yielding a SumHead byte-identical to upstream.
    let layout = {
        let base_len = layout.strong_sum_length().get();
        let negotiated = config
            .compat_flags
            .unwrap_or(protocol::CompatibilityFlags::EMPTY);
        let eff_len = protocol::effective_s2length(negotiated, base_len);
        if eff_len == base_len {
            layout
        } else {
            let eff_nz = NonZeroU8::new(eff_len).expect("effective_s2length floors at 1");
            SignatureLayout::from_raw_parts(
                layout.block_length(),
                layout.remainder(),
                layout.block_count(),
                eff_nz,
            )
        }
    };

    let parallel = parallel_checksum_enabled();

    // Hash the basis block-by-block through a sliding read() window, never by
    // memory-mapping it. A large basis read one block at a time from a raw
    // `File` costs one read syscall per block (default block ~700 bytes), so a
    // multi-GB basis would issue millions of syscalls; a large buffered reader
    // amortises that to one read() per `MAX_MAP_SIZE` window while touching the
    // exact same bytes in the same order, so the per-block rolling and strong
    // sums - and therefore the wire signature and resulting delta - are
    // byte-identical to any other read path.
    //
    // The basis must never be mmap'd here: if another process truncates the
    // file mid-read (upstream's canonical example is a mailer rewriting the
    // file), dereferencing the now-unmapped tail raises SIGBUS while the kernel
    // faults the page in on our behalf, killing the process with no signal-safe
    // recovery. A read(2) past the shrunk EOF instead returns short, which the
    // signature generator reports as an I/O error; the caller then drops the
    // basis and falls back to a whole-file transfer.
    // upstream: fileio.c:274-277 comment + map_ptr() deliberately use read(2)
    // instead of mmap(2) on basis files for exactly this reason.
    // upstream: generator.c:2827-2830, :2832-2833, then :856-861 - the generator
    // names the basis it mapped, announces the file it is producing sums for,
    // and then reports the geometry `sum_sizes_sqroot()` chose. All three
    // precede the per-chunk sums below, and that order is the reason this whole
    // group lives here rather than split across the request writer.
    matching::trace_deltasum::trace_gen_mapped(&config.relative_name.display(), basis_size);
    matching::trace_deltasum::trace_generating_sums(config.ndx);
    matching::trace_deltasum::trace_sum_geometry(
        layout.block_count(),
        layout.remainder(),
        layout.block_length().get() as usize,
        layout.strong_sum_length().get(),
        basis_size,
    );

    let reader = std::io::BufReader::with_capacity(basis_reader_capacity(basis_size), basis_file);
    let signature = compute_basis_signature(
        reader,
        basis_size,
        layout,
        config.checksum_algorithm,
        parallel,
    );

    match signature {
        Ok(sig) => {
            // upstream: generator.c:897-902 - one line per generated chunk,
            // emitted as `generate_and_send_sums()` walks the basis. oc
            // computes the whole signature first (possibly in parallel), so the
            // trace is replayed here in block order rather than interleaved
            // with the hashing; the values and their order are identical.
            let block_length = u64::from(layout.block_length().get());
            for (position, block) in sig.blocks().iter().enumerate() {
                matching::trace_deltasum::trace_gen_chunk(
                    position as u64,
                    position as u64 * block_length,
                    block.len(),
                    block.rolling().value(),
                );
            }
            BasisFileResult {
                signature: Some(sig),
                basis_path: Some(basis_path),
                fnamecmp_type,
                xname,
                backup_notice: None,
                open_failure: None,
            }
        }
        Err(_) => BasisFileResult::EMPTY,
    }
}

/// Process-wide policy set by the `--checksum-threads` CLI flag, overriding the
/// bench-validated default (parallel-on above the threshold).
///
/// Installed once at CLI startup via [`set_checksum_threads_policy`]. Because
/// the basis signature is wire-visible and byte-identical regardless of thread
/// count, this is a pure local performance knob - it is never forwarded to the
/// upstream server as an argument, exactly like `--rayon-threads`.
static CHECKSUM_THREADS_POLICY: OnceLock<ChecksumThreadsPolicy> = OnceLock::new();

/// Resolved `--checksum-threads` behaviour for basis-signature hashing.
///
/// `auto`/`0` fans per-block checksums across the rayon pool for baseses at or
/// above [`PARALLEL_THRESHOLD_BYTES`]; `1` forces the sequential path; `N > 1`
/// is parallel with the rayon pool capped to `N` (the cap is applied by the CLI
/// via the shared `--rayon-threads` mechanism, so this variant only records the
/// parallel intent here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumThreadsPolicy {
    /// Parallel above the threshold using the available rayon pool.
    Auto,
    /// Force sequential hashing regardless of basis size.
    Sequential,
}

impl ChecksumThreadsPolicy {
    /// Whether this policy selects the parallel windowed generator.
    #[must_use]
    const fn is_parallel(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Installs the process-wide `--checksum-threads` policy.
///
/// Called once from CLI startup before any transfer begins. Later calls are
/// ignored (the first policy wins), matching the write-once semantics of the
/// other startup thread tunables.
pub fn set_checksum_threads_policy(policy: ChecksumThreadsPolicy) {
    let _ = CHECKSUM_THREADS_POLICY.set(policy);
}

/// Resolves whether the parallel windowed generator should be used.
///
/// Precedence: an explicit `--checksum-threads` policy wins; otherwise the
/// `OC_RSYNC_PARALLEL_CHECKSUM` env var is consulted as a documented override
/// (`0`/`false`/`no` forces sequential); absent both, the bench-validated
/// default is parallel-on. The wire output is byte-identical either way.
fn parallel_checksum_enabled() -> bool {
    if let Some(policy) = CHECKSUM_THREADS_POLICY.get() {
        return policy.is_parallel();
    }
    static ENV_DEFAULT: OnceLock<bool> = OnceLock::new();
    *ENV_DEFAULT.get_or_init(|| {
        std::env::var("OC_RSYNC_PARALLEL_CHECKSUM").map_or(true, |v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
    })
}

/// Computes the basis signature, choosing the bounded-memory parallel windowed
/// generator when `parallel` is set and the basis is large enough to amortise
/// the rayon scheduling overhead (>= [`PARALLEL_THRESHOLD_BYTES`]). Output is
/// byte-identical to the sequential path regardless of which branch is taken -
/// per-block sums depend only on the block bytes, and both paths emit blocks in
/// strict index order.
fn compute_basis_signature<R: std::io::Read>(
    reader: R,
    basis_size: u64,
    layout: SignatureLayout,
    algorithm: SignatureAlgorithm,
    parallel: bool,
) -> Result<FileSignature, SignatureError> {
    if parallel && basis_size >= PARALLEL_THRESHOLD_BYTES {
        generate_file_signature_windowed(reader, layout, algorithm)
    } else {
        generate_file_signature(reader, layout, algorithm)
    }
}

/// Finds a basis file for delta transfer using the provided configuration.
///
/// Search order:
/// 1. Exact file at destination path
/// 2. Reference directories (in order provided)
/// 3. Fuzzy matching in destination directory (if enabled)
///
/// # Upstream Reference
///
/// - `generator.c:2275` - Basis file selection in `recv_generator()`
/// - `generator.c:2412` - Fuzzy matching via `find_fuzzy_basis()`
/// - `generator.c:2203` - Reference directory checking
pub fn find_basis_file_with_config(config: &BasisFileConfig<'_>) -> BasisFileResult {
    // upstream: generator.c:2762 - `whole_file` is tested only after the basis
    // was chosen, so the choice (and its wire byte) survives; only the sums go.
    if config.whole_file {
        return whole_file_basis(config);
    }

    let sig_config = SignatureGenerationConfig::from_basis_config(config);

    // upstream: generator.c:2648-2654,2752-2757 - a regular file under
    // --partial-dir becomes the basis at prepare_to_open whatever was chosen
    // before it, the destination included. The destination quick check has
    // already ruled out an up-to-date file by the time a basis is sought.
    if let Some(partial) = find_partial_entry(config) {
        return match partial.opened {
            Ok((file, size)) => generate_basis_signature(
                file,
                size,
                partial.path,
                protocol::FnameCmpType::PartialDir,
                None,
                sig_config,
            ),
            // upstream: generator.c:2789-2803 - the request still names the
            // partial file, with an empty sum head.
            Err(error) => BasisFileResult {
                basis_path: Some(partial.path),
                fnamecmp_type: protocol::FnameCmpType::PartialDir,
                open_failure: Some(error),
                ..BasisFileResult::EMPTY
            },
        };
    }

    // Then the exact destination, reference dirs, and fuzzy, in that order.
    // The exact destination basis is reported to the sender as FNAMECMP_FNAME
    // (no basis-type byte).
    let dest_basis = match open_dest_basis(config) {
        Ok(opened) => Some(opened),
        // upstream: generator.c:2789-2803 - a destination that exists but does
        // not open is reported and then treated as missing: the file is
        // requested whole. The reference-dir and fuzzy lookups ran earlier,
        // under `statret != 0` (:2629,2657), so neither replaces it.
        Err(error) if destination_file_stands(config, &error) => {
            return BasisFileResult {
                open_failure: Some(error),
                ..BasisFileResult::EMPTY
            };
        }
        Err(_) => None,
    };
    if let Some((file, size, path)) = dest_basis {
        // upstream: generator.c:2806-2825 - on the delta path, once the
        // destination basis has opened (`inplace && make_backups > 0 &&
        // fnamecmp_type == FNAMECMP_FNAME`), the generator creates the backup
        // copy of the pre-image and retags `fnamecmp_type = FNAMECMP_BACKUP`.
        // Upstream streams the copy during `generate_and_send_sums()`
        // (generator.c:2806-2809); oc copies first, then signs the copy - the
        // same bytes, taken at the same point, strictly before the receiver's
        // first in-place write. Selecting the copy as `basis_path` is what
        // lets matched blocks be read from the pristine pre-image while the
        // destination is overwritten in place, in any order (the BACKUP tag
        // clears the sender's `updating_basis_file`, sender.c:688-689).
        if let Some(spec) = &config.inplace_backup
            && let Some(backup_basis) = try_inplace_backup_basis(config, spec, sig_config)
        {
            return backup_basis;
        }
        return generate_basis_signature(
            file,
            size,
            path,
            protocol::FnameCmpType::Fname,
            None,
            sig_config,
        );
    }

    // upstream: generator.c:1196 - when the destination is absent, a basis found
    // in reference dir j (`--compare-dest`/`--copy-dest`/`--link-dest`) whose
    // content differs is tagged FNAMECMP_BASIS_DIR_LOW + j. That sets
    // ITEM_BASIS_TYPE_FOLLOWS (generator.c:2877) so the peer reads the trailing
    // basis-dir index byte; no xname follows (a basis-dir tag is below
    // FNAMECMP_FUZZY, generator.c:2879).
    if let Some((file, size, path, index)) =
        try_reference_directories(config.relative_path, config.reference_directories)
    {
        return generate_basis_signature(
            file,
            size,
            path,
            basis_dir_fnamecmp_type(index),
            None,
            sig_config,
        );
    }

    // upstream: generator.c:937,984,2879-2882 - a fuzzy match is tagged
    // FNAMECMP_FUZZY + i (0x83 for the dest dir, 0x83 + k + 1 for reference dir
    // k) and its basename is sent as the ITEM_XNAME_FOLLOWS vstring so the peer's
    // receiver can open the same basis.
    if config.fuzzy_level > 0
        && let Some(fuzzy) = try_fuzzy_match(
            config.relative_path,
            config.dest_dir,
            config.target_size,
            config.target_mtime,
            config.fuzzy_level,
            config.reference_directories,
        )
    {
        return generate_basis_signature(
            fuzzy.file,
            fuzzy.size,
            fuzzy.path,
            fuzzy.fnamecmp_type,
            fuzzy.xname,
            sig_config,
        );
    }

    BasisFileResult::EMPTY
}

/// A regular file standing at the `--partial-dir` name of the wanted file.
struct PartialEntry {
    path: PathBuf,
    /// The open file and its size, or why the file could not be opened.
    opened: std::io::Result<(fs::File, u64)>,
}

/// The same-named regular file under `--partial-dir`, when there is one.
///
/// A relative partial dir names a directory below the destination, so it is
/// resolved through the secure walk beneath the pinned destination: a partial
/// dir that is a symlink to an absolute path, or one that climbs above the
/// destination, yields no basis rather than a file read from outside the tree.
///
/// A file that stands there but may not be read is still returned: upstream
/// chooses it by `link_stat()` alone, and a daemon that did not name it would
/// let `--delay-updates` move the new file onto it.
///
/// upstream: generator.c:2648-2654 `partial_dir_fname()` + `link_stat()` +
/// `S_ISREG`; `link_stat()` resolves the relative name with the secure walk
/// (syscall.c:2807 `do_lstat_at()`), and a refusal leaves `partialptr` NULL.
fn find_partial_entry(config: &BasisFileConfig<'_>) -> Option<PartialEntry> {
    let dir = config.partial_dir?;
    let path = crate::temp_guard::partial_dir_fname(config.file_path, dir)?;
    let by_path = dir.is_absolute() || daemon_lookup_is_unconfined();
    let opened = if by_path {
        fast_io::open_basis_nofollow(&path)
    } else {
        open_relative_partial(
            #[cfg(unix)]
            config.sandbox,
            #[cfg(unix)]
            Some(config.dest_dir),
            config.file_path,
            dir,
            &path,
        )
    }
    .and_then(|file| {
        let size = file.metadata()?.len();
        Ok((file, size))
    });
    // Only a permission failure leaves a regular file in doubt; every other
    // error is a missing entry, a non-regular one or a refused walk.
    if let Err(error) = &opened
        && (error.kind() != std::io::ErrorKind::PermissionDenied
            || !partial_file_stands(config, &path, by_path))
    {
        return None;
    }
    Some(PartialEntry { path, opened })
}

/// Whether a daemon's generator looks a relative partial file up by path.
///
/// With `insecure links = yes`, or in a module chrooted to its own root, its
/// lookup follows a symlink or a `..` that the receiver's own open refuses.
/// The daemon then ends the transfer before anything is moved onto that file.
///
/// upstream: syscall.c:136-150 `secure_relpath_active()` is 0 in both cases;
/// receiver.c:1214-1225 opens without that test, :1251-1263 refuses.
fn daemon_lookup_is_unconfined() -> bool {
    use fast_io::confinement::{
        session_is_daemon, session_is_plain_chroot, session_optout_allowed,
    };
    session_is_daemon() && (session_optout_allowed() || session_is_plain_chroot())
}

/// Whether `path`, a partial file that did not open, is a regular file. It is
/// resolved the way the failed open resolved it.
///
/// A confined lookup cannot judge a name that holds `..`: the kernel sandbox
/// refuses its open with the same errno as an unreadable file, but not its
/// stat, which would see a file outside the module.
fn partial_file_stands(
    config: &BasisFileConfig<'_>,
    path: &std::path::Path,
    by_path: bool,
) -> bool {
    if !by_path
        && path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return false;
    }
    #[cfg(unix)]
    if !by_path
        && config.sandbox.is_some()
        && let Ok(relative) = path.strip_prefix(config.dest_dir)
    {
        return fast_io::lstat_via_sandbox_or_fallback(
            config.sandbox,
            config.dest_dir,
            relative,
            path,
        )
        .is_ok_and(|meta| meta.is_file());
    }
    #[cfg(not(unix))]
    let _ = config;
    if by_path {
        fast_io::destination_at::symlink_metadata(path)
    } else {
        fast_io::destination_at::symlink_metadata_secure(path)
    }
    .is_ok_and(|meta| meta.is_file())
}

/// Opens `partial`, the relative `--partial-dir` `dir`'s entry for `file_path`,
/// through the secure walk beneath the destination: the sandbox when one is
/// held, else the pin, else the directory the receiver entered - `dest_dir`,
/// or the parent of a single-file destination.
///
/// The generator's lookup and the receiver's own open both come here, so a
/// sender that names `FNAMECMP_PARTIAL_DIR` cannot select a file the lookup
/// refuses. Neither honours `--insecure-links`; upstream's receiver does not
/// either, and would drop what its generator had found.
///
/// upstream: receiver.c:1214-1225 `secure_relative_open(NULL, fnamecmp,
/// O_RDONLY, 0)`, which refuses a `..` component before any syscall
/// (syscall.c:3786-3790).
pub(crate) fn open_relative_partial(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    #[cfg(unix)] dest_dir: Option<&std::path::Path>,
    file_path: &std::path::Path,
    dir: &std::path::Path,
    partial: &std::path::Path,
) -> std::io::Result<fs::File> {
    if engine::partial_dir_climbs(dir) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let entered = file_path.parent().unwrap_or(std::path::Path::new("."));
    #[cfg(unix)]
    if let Some(dest_dir) = dest_dir
        && let Ok(relative) = partial.strip_prefix(dest_dir)
    {
        return match sandbox {
            Some(_) => {
                fast_io::open_basis_via_sandbox_or_fallback(sandbox, dest_dir, relative, partial)
            }
            None if dir
                .components()
                .any(|part| part == std::path::Component::ParentDir) =>
            {
                open_module_anchored_partial(dest_dir, relative)
            }
            None => fast_io::open_basis_secure(dest_dir, partial),
        };
    }
    fast_io::open_basis_secure(entered, partial)
}

/// Opens `relative`, a partial entry whose `--partial-dir` holds `..`, for a
/// daemon receiver that holds no sandbox (`insecure links = yes`).
///
/// The walk starts at the module root, so the entry may sit beside the
/// destination but never outside the module.
///
/// upstream: syscall.c:3747-3777 - the re-anchor prefixes the current
/// directory's module-relative path; it has no `insecure links` opt-out.
#[cfg(unix)]
fn open_module_anchored_partial(
    dest_dir: &std::path::Path,
    relative: &std::path::Path,
) -> std::io::Result<fs::File> {
    let refused = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let root = fast_io::confinement::session_confinement_root().ok_or_else(refused)?;
    // The session root is a physical path, so the destination is compared as one.
    let entered = dest_dir.canonicalize()?;
    let inside = entered.strip_prefix(&root).map_err(|_| refused())?;
    fast_io::open_basis_secure(&root, &root.join(inside).join(relative))
}

/// The basis a `--whole-file` request names, without reading it.
///
/// Upstream chooses the basis before it tests `whole_file`, sends its
/// `fnamecmp_type` byte (and a fuzzy match's basename) with the request, and
/// only then writes an empty sum head instead of block sums. The receiver
/// opens that basis for `dest_mode()`. The destination itself is
/// `FNAMECMP_FNAME`, which carries no byte, so it needs no lookup; nor does a
/// transfer with no `--partial-dir`, `--fuzzy` or reference dir. The
/// `--inplace --backup` retag is a delta-path step (generator.c:2806) and is
/// not applied here.
///
/// upstream: generator.c:2629-2657,2752-2762 (choice), :2877-2882 (wire),
/// :2905 (empty sum head)
fn whole_file_basis(config: &BasisFileConfig<'_>) -> BasisFileResult {
    let named = |path, fnamecmp_type, xname| BasisFileResult {
        signature: None,
        basis_path: Some(path),
        fnamecmp_type,
        xname,
        backup_notice: None,
        open_failure: None,
    };
    if let Some(partial) = find_partial_entry(config) {
        return named(partial.path, protocol::FnameCmpType::PartialDir, None);
    }
    if config.reference_directories.is_empty() && config.fuzzy_level == 0 {
        return BasisFileResult::EMPTY;
    }
    // upstream: generator.c:2629,2657 - reference dirs and fuzzy are searched
    // only for a destination that is not already a regular file.
    let destination_exists = fast_io::destination_at::symlink_metadata(config.file_path)
        .is_ok_and(|meta| meta.is_file());
    if destination_exists {
        return BasisFileResult::EMPTY;
    }
    if let Some((_, _, path, index)) =
        try_reference_directories(config.relative_path, config.reference_directories)
    {
        return named(path, basis_dir_fnamecmp_type(index), None);
    }
    if config.fuzzy_level > 0
        && let Some(fuzzy) = try_fuzzy_match(
            config.relative_path,
            config.dest_dir,
            config.target_size,
            config.target_mtime,
            config.fuzzy_level,
            config.reference_directories,
        )
    {
        return named(fuzzy.path, fuzzy.fnamecmp_type, fuzzy.xname);
    }
    BasisFileResult::EMPTY
}

/// Creates the `--inplace --backup` pre-image copy and selects it as the delta
/// basis, tagged `FNAMECMP_BACKUP` (upstream: generator.c:2806-2825).
///
/// Returns `None` - falling back to the plain `FNAMECMP_FNAME` destination
/// basis - when the copy or its signature fails. The destination is still
/// untouched at that point, so the disk thread's `make_inplace_backup` then
/// retries the copy before the first in-place write and surfaces any error
/// through its existing (fatal) path; nothing is reported from here because a
/// rayon signature worker's thread-local verbosity is never seeded.
fn try_inplace_backup_basis(
    config: &BasisFileConfig<'_>,
    spec: &InplaceBackupSpec<'_>,
    sig_config: SignatureGenerationConfig,
) -> Option<BasisFileResult> {
    let (backup_path, notice) =
        crate::disk_commit::make_backup_copy(config.file_path, spec.backup_config, spec.env)
            .ok()
            .flatten()?;
    // Sign the COPY, not the destination: the receiver resolves matched blocks
    // against `basis_path`, so the signature must describe those exact bytes
    // even if the destination changes underneath us. Upstream reaches the same
    // guarantee from the other side, writing the backup from the very bytes it
    // checksums (generate_and_send_sums, generator.c:2806-2809).
    let (file, size, path) = try_open_file(&backup_path)?;
    let mut result = generate_basis_signature(
        file,
        size,
        path,
        protocol::FnameCmpType::Backup,
        None,
        sig_config,
    );
    if result.is_empty() {
        return None;
    }
    result.backup_notice = Some(notice);
    Some(result)
}

/// Smallest read buffer the basis signature reader is given.
const MIN_BASIS_READER_CAPACITY: usize = 8 * 1024;

/// Read-buffer size for hashing a basis of `basis_size` bytes.
///
/// A basis smaller than the `MAX_MAP_SIZE` window needs no more buffer than
/// its own size, so many small files do not each pin a full window; the floor
/// keeps tiny files from degenerating into one read per block.
fn basis_reader_capacity(basis_size: u64) -> usize {
    usize::try_from(basis_size).map_or(MAX_MAP_SIZE, |n| {
        n.clamp(MIN_BASIS_READER_CAPACITY, MAX_MAP_SIZE)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    // WHY: every in-flight basis holds this buffer, so sizing it to the file
    // is the memory win; the floor and ceiling keep syscall counts bounded.
    #[test]
    fn basis_reader_capacity_tracks_the_file_within_bounds() {
        assert_eq!(basis_reader_capacity(0), MIN_BASIS_READER_CAPACITY);
        assert_eq!(basis_reader_capacity(100), MIN_BASIS_READER_CAPACITY);
        assert_eq!(basis_reader_capacity(100_000), 100_000);
        assert_eq!(basis_reader_capacity(MAX_MAP_SIZE as u64), MAX_MAP_SIZE);
        assert_eq!(basis_reader_capacity(u64::MAX), MAX_MAP_SIZE);
    }

    #[test]
    fn parallel_basis_signature_matches_sequential() {
        // The opt-in parallel path's signature goes over the wire to the
        // sender; any divergence from the sequential path would corrupt delta
        // reconstruction. Size exceeds PARALLEL_THRESHOLD_BYTES so the parallel
        // branch is actually exercised.
        use std::io::Cursor;
        let size = (PARALLEL_THRESHOLD_BYTES + 4096) as usize;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let layout = calculate_signature_layout(SignatureLayoutParams::new(
            size as u64,
            None,
            ProtocolVersion::NEWEST,
            NonZeroU8::new(16).unwrap(),
        ))
        .expect("layout");
        let sequential = compute_basis_signature(
            Cursor::new(data.clone()),
            size as u64,
            layout,
            SignatureAlgorithm::Md4,
            false,
        )
        .expect("sequential signature");
        let parallel = compute_basis_signature(
            Cursor::new(data),
            size as u64,
            layout,
            SignatureAlgorithm::Md4,
            true,
        )
        .expect("parallel signature");
        assert_eq!(
            sequential, parallel,
            "parallel basis signature diverged from sequential",
        );
    }

    #[test]
    fn checksum_threads_policy_maps_to_parallel_flag() {
        // The `--checksum-threads` policy must map to exactly the parallel
        // gate: auto -> parallel, sequential -> sequential. A regression here
        // would silently (dis)engage the parallel windowed generator.
        assert!(ChecksumThreadsPolicy::Auto.is_parallel());
        assert!(!ChecksumThreadsPolicy::Sequential.is_parallel());
    }

    #[test]
    fn checksum_threads_policy_paths_are_byte_identical() {
        // The `--checksum-threads` flag selects between the parallel windowed
        // generator (Auto) and the sequential generator (Sequential). Because
        // the basis signature is wire-visible, both policies MUST yield a
        // byte-identical FileSignature - otherwise the flag would corrupt
        // delta reconstruction depending on thread count. Size exceeds the
        // threshold so Auto actually engages the parallel branch.
        use std::io::Cursor;
        let size = (PARALLEL_THRESHOLD_BYTES * 4 + 4096) as usize;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let layout = calculate_signature_layout(SignatureLayoutParams::new(
            size as u64,
            None,
            ProtocolVersion::NEWEST,
            NonZeroU8::new(16).unwrap(),
        ))
        .expect("layout");

        let auto = compute_basis_signature(
            Cursor::new(data.clone()),
            size as u64,
            layout,
            SignatureAlgorithm::Md4,
            ChecksumThreadsPolicy::Auto.is_parallel(),
        )
        .expect("auto signature");
        let sequential = compute_basis_signature(
            Cursor::new(data),
            size as u64,
            layout,
            SignatureAlgorithm::Md4,
            ChecksumThreadsPolicy::Sequential.is_parallel(),
        )
        .expect("sequential signature");

        assert_eq!(
            auto, sequential,
            "--checksum-threads parallel and sequential paths must be byte-identical",
        );
    }

    /// Issue #715 regression (`symlink-dirlink-basis.test` test 1): when
    /// the destination directory is a symlink to a real directory, the
    /// receiver must open the basis file through the directory symlink.
    /// Upstream sets this expectation in `syscall.c:1297 do_open_at()` -
    /// the dirname is resolved with normal symlink-following semantics.
    #[cfg(unix)]
    #[test]
    fn try_open_file_follows_directory_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("real-dir");
        std::fs::create_dir(&real_dir).expect("mkdir");
        std::fs::write(real_dir.join("basis"), b"basis-bytes").expect("write basis");

        symlink("real-dir", tmp.path().join("dir")).expect("symlink dir -> real-dir");

        let through_link = tmp.path().join("dir").join("basis");
        let (mut file, size, path) =
            try_open_file(&through_link).expect("basis open must succeed through dir symlink");
        assert_eq!(size, b"basis-bytes".len() as u64);
        assert_eq!(path, through_link);
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).expect("read");
        assert_eq!(buf, b"basis-bytes");
    }

    /// Security regression: the receiver must NOT follow a symlinked
    /// basename pointing outside the destination tree (matches
    /// upstream's `O_NOFOLLOW` on the basename in `do_open_at()` and
    /// `secure_relative_open()` - the CVE-class defence the upstream
    /// test header references). A symlinked basis basename is treated
    /// as "no basis", forcing whole-file transfer.
    #[cfg(unix)]
    #[test]
    fn try_open_file_rejects_symlinked_basename() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let secret = tmp.path().join("secret");
        std::fs::write(&secret, b"do-not-leak").expect("write secret");

        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir).expect("mkdir dir");
        let basis = dir.join("basis");
        symlink(&secret, &basis).expect("symlink basis -> secret");

        assert!(
            try_open_file(&basis).is_none(),
            "symlinked basename must be refused so the receiver falls back to whole-file"
        );
    }

    /// Top-level basis path (`symlink-dirlink-basis.test` test 6): no
    /// dirname split needed. Equivalent to upstream's `if (!slash)
    /// return do_open(...)` short-circuit at `syscall.c:1331`.
    #[test]
    fn try_open_file_handles_top_level_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let basis = tmp.path().join("topfile");
        std::fs::write(&basis, b"top-bytes").expect("write");

        let (mut file, size, path) = try_open_file(&basis).expect("top-level open");
        assert_eq!(size, b"top-bytes".len() as u64);
        assert_eq!(path, basis);
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).expect("read");
        assert_eq!(buf, b"top-bytes");
    }

    /// Reference directory lookup (`--copy-dest` / `--link-dest`) goes
    /// through the same hardened open path. A symlinked basename inside
    /// a reference directory must also be rejected.
    #[cfg(unix)]
    #[test]
    fn try_reference_directories_rejects_symlinked_basename() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ref_root = tmp.path().join("ref");
        std::fs::create_dir(&ref_root).expect("mkdir ref");
        let secret = tmp.path().join("secret");
        std::fs::write(&secret, b"leak").expect("write secret");

        let sub = ref_root.join("sub");
        std::fs::create_dir(&sub).expect("mkdir sub");
        symlink(&secret, sub.join("basis")).expect("symlink basis -> secret");

        let ref_dirs = vec![ReferenceDirectory::new(
            crate::config::ReferenceDirectoryKind::Compare,
            ref_root,
        )];
        let rel = std::path::Path::new("sub").join("basis");

        assert!(
            try_reference_directories(&rel, &ref_dirs).is_none(),
            "reference-dir lookup must refuse symlinked basename"
        );
    }

    /// Byte-transparency gate for the windowed basis read: the signature
    /// computed by streaming a large basis through the production
    /// `BufReader`-over-`File` reader MUST be byte-identical to the signature
    /// computed by reading the same basis straight through a raw `File`. The
    /// signature is what the sender matches against, so any divergence between
    /// the two read paths would change the delta and break interop. Size spans
    /// several `MAX_MAP_SIZE` windows so the sliding read is exercised.
    #[cfg(unix)]
    #[test]
    fn windowed_basis_signature_equals_raw_file_signature() {
        use std::io::{BufReader, Write};

        // Multiple 256 KiB windows so the buffered reader refills repeatedly.
        let size = MAX_MAP_SIZE * 3 + 4096;
        // Non-trivial, non-repeating bytes so blocks hash distinctly and a
        // mis-read (wrong offset/length) would surface as a signature diff.
        let data: Vec<u8> = (0..size).map(|i| ((i * 31 + 7) % 251) as u8).collect();

        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("basis.bin");
        {
            let mut f = fs::File::create(&path).expect("create basis");
            f.write_all(&data).expect("write basis");
            f.flush().expect("flush");
        }

        let layout = calculate_signature_layout(SignatureLayoutParams::new(
            size as u64,
            None,
            ProtocolVersion::NEWEST,
            NonZeroU8::new(16).unwrap(),
        ))
        .expect("layout");

        let windowed = BufReader::with_capacity(
            MAX_MAP_SIZE,
            fast_io::open_basis_nofollow(&path).expect("open basis"),
        );
        let via_windowed = compute_basis_signature(
            windowed,
            size as u64,
            layout,
            SignatureAlgorithm::Md4,
            false,
        )
        .expect("windowed signature");

        let file = fast_io::open_basis_nofollow(&path).expect("open basis");
        let via_file =
            compute_basis_signature(file, size as u64, layout, SignatureAlgorithm::Md4, false)
                .expect("file signature");

        assert_eq!(
            via_windowed, via_file,
            "windowed basis signature diverged from raw-file signature",
        );

        // Also assert against the parallel path so the windowed read composes
        // with both signature generators used in production.
        let windowed_par = BufReader::with_capacity(
            MAX_MAP_SIZE,
            fast_io::open_basis_nofollow(&path).expect("open basis"),
        );
        let via_windowed_parallel = compute_basis_signature(
            windowed_par,
            size as u64,
            layout,
            SignatureAlgorithm::Md4,
            true,
        )
        .expect("windowed parallel signature");
        assert_eq!(
            via_windowed_parallel, via_file,
            "windowed parallel basis signature diverged from raw-file signature",
        );
    }

    /// End-to-end check that `generate_basis_signature` (the production entry,
    /// which streams the basis through the windowed `BufReader` reader) yields
    /// the same signature the raw-`File` path produces. Guards against the
    /// dispatch wrapper picking a divergent branch.
    #[cfg(unix)]
    #[test]
    fn generate_basis_signature_matches_raw_file() {
        use std::io::Write;

        // Span several windows so the sliding read is genuinely exercised.
        let size = MAX_MAP_SIZE * 2 + 1234;
        let data: Vec<u8> = (0..size).map(|i| ((i * 17 + 3) % 251) as u8).collect();

        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("basis.bin");
        {
            let mut f = fs::File::create(&path).expect("create basis");
            f.write_all(&data).expect("write basis");
            f.flush().expect("flush");
        }

        let cfg = SignatureGenerationConfig {
            ndx: 0,
            relative_name: std::path::Path::new("a.bin"),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            compat_flags: None,
            block_size: None,
        };

        // Production path (windowed BufReader over the basis file).
        let via_default = generate_basis_signature(
            fast_io::open_basis_nofollow(&path).expect("open basis"),
            size as u64,
            path.clone(),
            protocol::FnameCmpType::Fname,
            None,
            cfg,
        );

        // Reference: hash the same bytes straight through a raw `File`.
        let layout = calculate_signature_layout(SignatureLayoutParams::new(
            size as u64,
            None,
            ProtocolVersion::NEWEST,
            NonZeroU8::new(16).unwrap(),
        ))
        .expect("layout");
        let via_raw = compute_basis_signature(
            fast_io::open_basis_nofollow(&path).expect("open basis"),
            size as u64,
            layout,
            SignatureAlgorithm::Md4,
            parallel_checksum_enabled(),
        )
        .expect("raw signature");

        assert_eq!(
            via_default.signature.as_ref(),
            Some(&via_raw),
            "generate_basis_signature windowed read diverged from raw-file signature",
        );
        assert_eq!(via_default.basis_path.as_deref(), Some(path.as_path()));
    }

    /// Regression (#277): `generate_basis_signature` must survive the basis
    /// being truncated by another process after it is opened, returning an
    /// empty result (whole-file fallback) instead of dying by `SIGBUS`. The
    /// pre-fix path mmap'd baseses >= 64 KiB, so hashing a block past the
    /// shrunk EOF faulted an unmapped page and killed the process (exit 135 on
    /// Linux, 138 on Darwin). The windowed `read(2)` reader hits EOF early, the
    /// signature generator returns an error, and the basis is dropped. The
    /// layout is derived from the ORIGINAL size, mirroring the live path where
    /// the generator sizes the layout from the pre-truncation stat.
    #[cfg(unix)]
    #[test]
    fn generate_basis_signature_survives_concurrent_truncation() {
        use std::io::Write;

        // 1 MiB basis: well above the pre-fix 64 KiB mmap threshold.
        const BASIS_LEN: usize = 1024 * 1024;
        let data: Vec<u8> = (0..BASIS_LEN).map(|i| (i % 251) as u8).collect();

        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("basis.bin");
        {
            let mut f = fs::File::create(&path).expect("create basis");
            f.write_all(&data).expect("write basis");
            f.sync_all().ok();
        }

        let cfg = SignatureGenerationConfig {
            ndx: 0,
            relative_name: std::path::Path::new("a.bin"),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            compat_flags: None,
            block_size: None,
        };

        // Open the basis exactly as the live path does, then let "another
        // process" truncate it before the bytes are hashed.
        let basis_file = fast_io::open_basis_nofollow(&path).expect("open basis");
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("reopen for truncation")
            .set_len(8 * 1024)
            .expect("truncate basis");

        // Must not SIGBUS. Surviving to inspect the result is the assertion;
        // the shrunk basis yields the empty (whole-file fallback) result.
        let result = generate_basis_signature(
            basis_file,
            BASIS_LEN as u64,
            path,
            protocol::FnameCmpType::Fname,
            None,
            cfg,
        );
        assert!(
            result.signature.is_none(),
            "a basis truncated mid-read must fall back to whole-file transfer",
        );
    }

    /// The `--partial-dir` basis opens beneath the pinned destination, as
    /// upstream's generator opens `partialptr` by a name relative to the
    /// destination it entered (generator.c:2648-2654, receiver.c:1225-1230).
    /// After the destination is swapped for a symlink to a directory without
    /// the partial file, a by-path open finds nothing and the transfer would
    /// lose its basis - or, with a planted file, sign the attacker's.
    #[cfg(unix)]
    #[test]
    fn partial_dir_basis_opens_beneath_the_pinned_destination_after_a_swap() {
        struct PinGuard;
        impl Drop for PinGuard {
            fn drop(&mut self) {
                fast_io::confinement::clear_destination_root();
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(tmp.path()).expect("canonicalize");
        let dest_dir = base.join("dest");
        fs::create_dir_all(dest_dir.join(".rsync-partial")).expect("mkdir partial-dir");
        fs::create_dir(base.join("outside")).expect("mkdir outside");
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        fs::write(dest_dir.join(".rsync-partial/file.bin"), &data).expect("write partial");
        let anchor = fast_io::operator_open_destination(&dest_dir).expect("walk dest");
        fast_io::confinement::pin_destination_root(&dest_dir, anchor).expect("pin dest");
        let _guard = PinGuard;
        fs::rename(&dest_dir, base.join("entered")).expect("move dest aside");
        std::os::unix::fs::symlink(base.join("outside"), &dest_dir).expect("plant symlink");

        let dest_file = dest_dir.join("file.bin");
        let config = BasisFileConfig {
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir: &dest_dir,
            relative_path: std::path::Path::new("file.bin"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: Some(std::path::Path::new(".rsync-partial")),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        let result = find_basis_file_with_config(&config);

        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(
            result.signature.is_some(),
            "the partial basis must be read from the entered directory"
        );
    }

    /// How a partial-basis test confines `<tmp>/dest`: the process-wide pin
    /// a local copy, pull or push receiver holds, or the destination sandbox
    /// a daemon receiver holds instead of a pin.
    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum DestAnchor {
        Pin,
        Sandbox,
    }

    /// Confines `<tmp>/dest` by `anchor` with `dest/.rsync-partial` a symlink
    /// to `target` and `<tmp>/outside/pd/file.bin` and
    /// `<tmp>/dest/pdreal/file.bin` holding a partial, then asks for the basis
    /// of the absent `dest/file.bin`.
    #[cfg(unix)]
    fn partial_basis_through_symlink(
        anchor: DestAnchor,
        target: impl Fn(&std::path::Path) -> PathBuf,
    ) -> BasisFileResult {
        struct PinGuard;
        impl Drop for PinGuard {
            fn drop(&mut self) {
                fast_io::confinement::clear_destination_root();
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(tmp.path()).expect("canonicalize");
        let dest_dir = base.join("dest");
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        for dir in [base.join("outside/pd"), dest_dir.join("pdreal")] {
            fs::create_dir_all(&dir).expect("mkdir");
            fs::write(dir.join("file.bin"), &data).expect("write partial");
        }
        std::os::unix::fs::symlink(target(&base), dest_dir.join(".rsync-partial"))
            .expect("plant partial-dir symlink");
        let (_guard, sandbox) = match anchor {
            DestAnchor::Pin => {
                let fd = fast_io::operator_open_destination(&dest_dir).expect("walk dest");
                fast_io::confinement::pin_destination_root(&dest_dir, fd).expect("pin dest");
                (Some(PinGuard), None)
            }
            DestAnchor::Sandbox => (
                None,
                Some(fast_io::DirSandbox::open_root(&dest_dir).expect("sandbox dest")),
            ),
        };

        let dest_file = dest_dir.join("file.bin");
        let config = BasisFileConfig {
            sandbox: sandbox.as_ref(),
            ndx: 0,
            file_path: &dest_file,
            dest_dir: &dest_dir,
            relative_path: std::path::Path::new("file.bin"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: Some(std::path::Path::new(".rsync-partial")),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };
        find_basis_file_with_config(&config)
    }

    /// upstream: generator.c:2649-2655 `link_stat(partialptr)` resolves the
    /// relative partial dir with the secure walk (syscall.c:2807,
    /// :3506-3580), which refuses a symlink to an absolute path, so there is
    /// no partial basis and nothing outside the destination is read.
    #[cfg(unix)]
    #[test]
    fn partial_dir_symlinked_to_an_absolute_path_is_no_basis() {
        let result = partial_basis_through_symlink(DestAnchor::Pin, |base| base.join("outside/pd"));
        assert_ne!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(
            result.signature.is_none(),
            "a file outside the destination was signed"
        );
    }

    /// The same for a relative target that climbs above the destination: the
    /// secure walk refuses a `..` above its anchor (syscall.c:3511-3514).
    #[cfg(unix)]
    #[test]
    fn partial_dir_symlinked_above_the_destination_is_no_basis() {
        let result =
            partial_basis_through_symlink(DestAnchor::Pin, |_| PathBuf::from("../outside/pd"));
        assert_ne!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(
            result.signature.is_none(),
            "a file outside the destination was signed"
        );
    }

    /// Non-vacuity: a relative symlink that stays inside the destination is
    /// followed, whoever owns it, so the partial is still the basis.
    #[cfg(unix)]
    #[test]
    fn partial_dir_symlinked_inside_the_destination_is_the_basis() {
        let result = partial_basis_through_symlink(DestAnchor::Pin, |_| PathBuf::from("pdreal"));
        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(result.signature.is_some());
    }

    /// A daemon receiver holds a destination sandbox and no pin. Its
    /// generator applies the same secure walk (generator.c:2649-2655), so a
    /// partial dir symlinked to an absolute path is no basis there either.
    #[cfg(unix)]
    #[test]
    fn sandboxed_partial_dir_symlinked_to_an_absolute_path_is_no_basis() {
        let result =
            partial_basis_through_symlink(DestAnchor::Sandbox, |base| base.join("outside/pd"));
        assert_ne!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(
            result.signature.is_none(),
            "a file outside the destination was signed"
        );
    }

    /// The sandboxed generator refuses a `..` above the destination too
    /// (syscall.c:3511-3514).
    #[cfg(unix)]
    #[test]
    fn sandboxed_partial_dir_symlinked_above_the_destination_is_no_basis() {
        let result =
            partial_basis_through_symlink(DestAnchor::Sandbox, |_| PathBuf::from("../outside/pd"));
        assert_ne!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(
            result.signature.is_none(),
            "a file outside the destination was signed"
        );
    }

    /// Non-vacuity for the sandboxed generator: an in-tree symlink is
    /// followed and the partial is the basis.
    #[cfg(unix)]
    #[test]
    fn sandboxed_partial_dir_symlinked_inside_the_destination_is_the_basis() {
        let result =
            partial_basis_through_symlink(DestAnchor::Sandbox, |_| PathBuf::from("pdreal"));
        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(result.signature.is_some());
    }

    /// Issue #264 regression: when the destination is absent but an
    /// interrupted transfer left a same-named file under `--partial-dir`, the
    /// generator must select that partial file as the delta basis and tag it
    /// `FNAMECMP_PARTIAL_DIR` (0x81) so a delta - not a whole file - is sent.
    /// upstream: generator.c:2173-2179 + prepare_to_open (generator.c:2286-2291).
    #[test]
    fn partial_dir_basis_selected_when_dest_absent() {
        use std::io::Write;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        // Destination file does NOT exist; a partial file with prior content
        // lives under the relative partial-dir next to it.
        let partial_dir = dest_dir.join(".rsync-partial");
        std::fs::create_dir(&partial_dir).expect("mkdir partial-dir");
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = fs::File::create(partial_dir.join("file.bin")).expect("create partial");
            f.write_all(&data).expect("write partial");
            f.flush().expect("flush");
        }

        let dest_file = dest_dir.join("file.bin");
        let rel = std::path::Path::new("file.bin");
        let partial_rel = std::path::Path::new(".rsync-partial");
        let config = BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir,
            relative_path: rel,
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: Some(partial_rel),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        let result = find_basis_file_with_config(&config);
        assert!(
            result.signature.is_some(),
            "a partial-dir basis must yield a signature (delta transfer), not EMPTY"
        );
        assert_eq!(
            result.basis_path.as_deref(),
            Some(partial_dir.join("file.bin").as_path()),
            "the basis path must point at the partial-dir file"
        );
        assert_eq!(
            result.fnamecmp_type,
            protocol::FnameCmpType::PartialDir,
            "the basis must be tagged FNAMECMP_PARTIAL_DIR so 0x81 is sent on the wire"
        );
    }

    /// WHY: upstream's lookup of `partial_dir_fname(fname)` is
    /// `link_stat()` through the secure relative walk, which refuses a name
    /// with a `..` component with `EINVAL` before any syscall
    /// (syscall.c:3368-3384, :3786-3790). `--partial-dir=../out` therefore
    /// never makes a file outside the destination the basis; the transfer
    /// runs as if no partial file existed.
    #[test]
    fn climbing_partial_dir_is_never_the_basis() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let result = find_basis_with_climbing_partial_dir(tmp.path(), |_| {});
        assert_ne!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(
            result.signature.is_none(),
            "a file outside the destination was signed"
        );
        assert!(result.basis_path.is_none(), "{:?}", result.basis_path);
    }

    /// WHY: upstream refuses the `..` name before any syscall
    /// (syscall.c:3786-3790), so the file outside the destination is never
    /// opened at all. Refusing it only after the open still reaches it - a
    /// FIFO gains a reader, a device runs its open handler - which is exactly
    /// what the check exists to prevent. inotify reports any open of `out/`'s
    /// entries synchronously, so an empty queue after the lookup proves none.
    #[cfg(target_os = "linux")]
    #[test]
    fn climbing_partial_dir_is_refused_before_any_open() {
        use rustix::fs::inotify;

        let tmp = tempfile::tempdir().expect("tempdir");
        let inot = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)
            .expect("inotify init");
        find_basis_with_climbing_partial_dir(tmp.path(), |out| {
            inotify::add_watch(&inot, out, inotify::WatchFlags::OPEN).expect("watch out/");
        });

        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
        let mut events = inotify::Reader::new(&inot, &mut buf);
        match events.next() {
            Err(error) if error == rustix::io::Errno::AGAIN => {}
            Ok(event) => panic!(
                "a file outside the destination was opened: {:?}",
                event.file_name()
            ),
            Err(error) => panic!("inotify read: {error}"),
        }
    }

    /// Runs the basis lookup for `dst/file.bin` with `--partial-dir=../out`
    /// and an `out/file.bin` planted outside the destination. `watch` sees
    /// `out/` after the plant and before the lookup.
    fn find_basis_with_climbing_partial_dir(
        root: &std::path::Path,
        watch: impl FnOnce(&std::path::Path),
    ) -> BasisFileResult {
        let dest_dir = root.join("dst");
        fs::create_dir(&dest_dir).expect("mkdir dst");
        let out = root.join("out");
        fs::create_dir(&out).expect("mkdir out");
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        fs::write(out.join("file.bin"), &data).expect("plant outside file");
        watch(&out);

        let dest_file = dest_dir.join("file.bin");
        let config = BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir: &dest_dir,
            relative_path: std::path::Path::new("file.bin"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: Some(std::path::Path::new("../out")),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        find_basis_file_with_config(&config)
    }

    /// WHY: in a module chrooted to its own root, 3.5.2's generator names a
    /// partial file that `..` reaches and its receiver refuses to open it, so
    /// the daemon exits before the file is touched. Not naming it would let
    /// `--delay-updates` move the new file onto it.
    ///
    /// upstream: syscall.c:3765, receiver.c:1251-1263
    #[cfg(unix)]
    #[test]
    fn plain_chroot_names_a_climbing_partial_but_does_not_open_it() {
        use fast_io::confinement::{ModuleState, install_daemon_session};
        install_daemon_session(ModuleState {
            root: Some(PathBuf::from("/")),
            chrooted: true,
            selected: true,
            ..ModuleState::default()
        });
        let tmp = tempfile::tempdir().expect("tempdir");

        let named = find_basis_with_climbing_partial_dir(tmp.path(), |_| {});

        assert_eq!(named.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        let partial = named.basis_path.expect("the partial file is named");
        let dest_dir = partial.ancestors().nth(3).expect("dest dir");
        open_relative_partial(
            None,
            Some(dest_dir),
            &dest_dir.join("file.bin"),
            std::path::Path::new("../out"),
            &partial,
        )
        .expect_err("the receiver's own open refuses `..`");
    }

    /// Looks `root/dst/f` up with `--partial-dir=pd`.
    #[cfg(unix)]
    fn find_basis_with_partial_dir_pd(root: &std::path::Path, whole_file: bool) -> BasisFileResult {
        let dest_dir = root.join("dst");
        let dest_file = dest_dir.join("f");
        find_basis_file_with_config(&BasisFileConfig {
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir: &dest_dir,
            relative_path: std::path::Path::new("f"),
            target_size: 7,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: Some(std::path::Path::new("pd")),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        })
    }

    /// WHY: 3.5.2 looks the partial file up by path in a plain chroot and with
    /// `insecure links = yes`, so a daemon names one behind a symlink that its
    /// receiver then refuses, and exits before `--delay-updates` replaces it.
    /// Every other session keeps the confined lookup and names nothing.
    ///
    /// upstream: syscall.c:136-150, receiver.c:1251-1263
    #[cfg(unix)]
    #[test]
    fn unconfined_daemon_names_a_partial_behind_a_leaving_symlink() {
        use fast_io::confinement::{ModuleInsecureLinks, ModuleState, install_daemon_session};
        for (chrooted, insecure, named) in [
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dest = tmp.path().join("dst");
            for dir in [&dest, &tmp.path().join("out")] {
                fs::create_dir(dir).expect("mkdir");
            }
            fs::write(tmp.path().join("out/f"), b"partial").expect("write");
            std::os::unix::fs::symlink("../out", dest.join("pd")).expect("symlink");
            let root = if chrooted {
                PathBuf::from("/")
            } else {
                dest.clone()
            };
            install_daemon_session(ModuleState {
                root: Some(root),
                chrooted,
                selected: true,
                insecure_links: ModuleInsecureLinks::from_module_config(insecure),
            });

            let found = find_basis_with_partial_dir_pd(tmp.path(), false);

            let case = format!("chrooted={chrooted} insecure={insecure}");
            let is_named = found.fnamecmp_type == protocol::FnameCmpType::PartialDir;
            assert_eq!(is_named, named, "{case}");
            open_relative_partial(
                None,
                Some(&dest),
                &dest.join("f"),
                std::path::Path::new("pd"),
                &dest.join("pd/f"),
            )
            .expect_err("the receiver's own open refuses the symlink");
        }
    }

    /// WHY: under the kernel sandbox the open of `../esc/f`, where `esc` leaves
    /// the module, fails like an unreadable file while its stat succeeds. A
    /// confined daemon that named it would refuse a push 3.5.2 delivers.
    #[cfg(unix)]
    #[test]
    fn a_confined_daemon_never_names_an_unopened_climbing_partial() {
        use fast_io::confinement::{ModuleState, install_daemon_session};
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        install_daemon_session(ModuleState {
            root: Some(tmp.path().to_path_buf()),
            chrooted: false,
            selected: true,
            ..ModuleState::default()
        });
        let mut readable = false;

        let found = find_basis_with_climbing_partial_dir(tmp.path(), |out| {
            let file = out.join("file.bin");
            fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).expect("chmod");
            readable = fs::File::open(&file).is_ok();
        });

        let named = found.fnamecmp_type == protocol::FnameCmpType::PartialDir;
        // Only a privileged reader, whose open succeeds, may name it.
        assert_eq!(named, readable);
        assert!(found.open_failure.is_none());
    }

    /// WHY: 3.5.2 picks the partial file by `link_stat()`, so one it may not
    /// read is still named, without block sums. A daemon that did not name it
    /// would go on and let `--delay-updates` replace the file.
    ///
    /// upstream: generator.c:2648-2651, :2789-2803
    #[cfg(unix)]
    #[test]
    fn an_unreadable_partial_file_is_named_without_sums() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let partial = tmp.path().join("dst/pd/f");
        fs::create_dir_all(partial.parent().unwrap()).expect("mkdir");
        fs::write(&partial, b"partial").expect("write");
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o000)).expect("chmod");
        // A privileged reader opens it all the same; both arms must name it.
        let readable = fs::File::open(&partial).is_ok();

        for whole_file in [false, true] {
            let found = find_basis_with_partial_dir_pd(tmp.path(), whole_file);

            assert_eq!(found.fnamecmp_type, protocol::FnameCmpType::PartialDir);
            assert_eq!(found.basis_path.as_deref(), Some(partial.as_path()));
            assert_eq!(found.signature.is_some(), readable && !whole_file);
            assert_eq!(found.open_failure.is_some(), !readable && !whole_file);
        }
    }

    /// WHY: with `insecure links = yes` a daemon holds no sandbox, but 3.5.2
    /// still resolves `..` from the module root: a partial beside the
    /// destination is the basis, one outside the module is not.
    ///
    /// upstream: syscall.c:3747-3777
    #[cfg(unix)]
    #[test]
    fn insecure_links_module_anchors_a_climbing_partial_at_the_module_root() {
        use fast_io::confinement::{ModuleInsecureLinks, ModuleState, install_daemon_session};
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("m/dst");
        for dir in [&dest, &tmp.path().join("m/out"), &tmp.path().join("x")] {
            fs::create_dir_all(dir).expect("mkdir");
            fs::write(dir.join("f"), b"partial").expect("write");
        }
        std::os::unix::fs::symlink("../x", tmp.path().join("m/esc")).expect("symlink");
        install_daemon_session(ModuleState {
            root: Some(tmp.path().join("m")),
            chrooted: false,
            selected: true,
            insecure_links: ModuleInsecureLinks::from_module_config(true),
        });
        let open = |dir: &str| {
            let dir = std::path::Path::new(dir);
            let file = dest.join("f");
            open_relative_partial(None, Some(&dest), &file, dir, &dest.join(dir).join("f"))
        };

        open("../out").expect("a partial inside the module opens");
        open("../../x").expect_err("above the module root");
        open("../esc").expect_err("a symlink leaving the module");
    }

    // WHY: upstream makes a regular --partial-dir file the basis at
    // prepare_to_open even when the destination exists (generator.c:2752-2757),
    // so the delta runs against the interrupted transfer's bytes and the
    // receiver takes dest_mode()'s bits from the partial. Preferring the
    // destination sent no basis byte and deltaed against older content.
    #[test]
    fn partial_dir_basis_preferred_over_an_existing_destination() {
        use std::io::Write;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = fs::File::create(dest_dir.join("file.bin")).expect("create dest");
            f.write_all(&data).expect("write dest");
            f.flush().expect("flush");
        }
        let partial_dir = dest_dir.join(".rsync-partial");
        std::fs::create_dir(&partial_dir).expect("mkdir partial-dir");
        std::fs::write(partial_dir.join("file.bin"), b"stale").expect("write partial");

        let dest_file = dest_dir.join("file.bin");
        let config = BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir,
            relative_path: std::path::Path::new("file.bin"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: Some(std::path::Path::new(".rsync-partial")),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        let result = find_basis_file_with_config(&config);
        assert_eq!(
            result.basis_path.as_deref(),
            Some(partial_dir.join("file.bin").as_path())
        );
        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert!(
            result.signature.is_some(),
            "a delta request signs the partial"
        );
    }

    /// A `--whole-file` request against `dest_dir` for `file.bin`, with the
    /// given partial dir, fuzzy level and reference dirs.
    fn whole_file_config<'a>(
        dest_dir: &'a std::path::Path,
        dest_file: &'a std::path::Path,
        partial_dir: Option<&'a std::path::Path>,
        fuzzy_level: u8,
        reference_directories: &'a [ReferenceDirectory],
    ) -> BasisFileConfig<'a> {
        BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: dest_file,
            dest_dir,
            relative_path: std::path::Path::new("file.bin"),
            target_size: 4096,
            target_mtime: 0,
            fuzzy_level,
            reference_directories,
            partial_dir,
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: true,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        }
    }

    // WHY: upstream chooses the basis before it tests whole_file
    // (generator.c:2752-2762) and still sends its type byte (:2877-2880); only
    // the sum head is empty (:2905). Without the byte the receiver opens no
    // partial and dest_mode() falls to the new-file mode.
    #[test]
    fn whole_file_still_names_a_partial_dir_basis() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        let partial_dir = dest_dir.join(".rsync-partial");
        std::fs::create_dir(&partial_dir).expect("mkdir partial-dir");
        std::fs::write(partial_dir.join("file.bin"), b"partial").expect("write partial");
        std::fs::write(dest_dir.join("file.bin"), b"dest").expect("write dest");
        let dest_file = dest_dir.join("file.bin");

        let result = find_basis_file_with_config(&whole_file_config(
            dest_dir,
            &dest_file,
            Some(std::path::Path::new(".rsync-partial")),
            0,
            &[],
        ));
        assert!(result.signature.is_none(), "-W sends no block sums");
        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::PartialDir);
        assert_eq!(
            result.basis_path.as_deref(),
            Some(partial_dir.join("file.bin").as_path())
        );
    }

    // WHY: under -W upstream still runs the fuzzy search for a missing
    // destination (generator.c:2657) and sends Fuzzy(0) plus the basename as
    // the xname (:2879-2882), so the receiver opens that same file.
    #[test]
    fn whole_file_still_names_a_fuzzy_basis_for_a_missing_destination() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        std::fs::write(dest_dir.join("file.bin.old"), vec![7u8; 4096]).expect("write fuzzy");
        let dest_file = dest_dir.join("file.bin");

        let result =
            find_basis_file_with_config(&whole_file_config(dest_dir, &dest_file, None, 1, &[]));
        assert!(result.signature.is_none(), "-W sends no block sums");
        assert!(
            result.fnamecmp_type.is_fuzzy(),
            "got {:?}",
            result.fnamecmp_type
        );
        assert_eq!(result.xname.as_deref(), Some(&b"file.bin.old"[..]));
    }

    // WHY: upstream searches fuzzy and reference dirs only for a destination
    // that is not a regular file (generator.c:2629,2657); an existing one is
    // FNAMECMP_FNAME, which sends no byte.
    #[test]
    fn whole_file_with_an_existing_destination_names_no_basis() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        std::fs::write(dest_dir.join("file.bin"), b"dest").expect("write dest");
        std::fs::write(dest_dir.join("file.bin.old"), vec![7u8; 4096]).expect("write fuzzy");
        let dest_file = dest_dir.join("file.bin");

        let result =
            find_basis_file_with_config(&whole_file_config(dest_dir, &dest_file, None, 1, &[]));
        assert!(result.basis_path.is_none());
        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::Fname);
    }

    /// A `--fuzzy` match found in the destination directory must be selected as
    /// a delta basis (not a whole-file send) AND advertised as FNAMECMP_FUZZY
    /// (0x83) with the basis basename as the xname, so a remote peer opens the
    /// same basis. upstream: generator.c:2199,2879-2882.
    #[test]
    fn fuzzy_match_tagged_fuzzy_with_basename_xname() {
        use std::io::Write;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        // Target "data.txt" is absent; a same-suffix candidate "data2.txt" sits
        // beside it. The shared ".txt" suffix keeps the fuzzy distance under the
        // cap (upstream weights suffix mismatches x10, generator.c:970).
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = fs::File::create(dest_dir.join("data2.txt")).expect("create candidate");
            f.write_all(&data).expect("write candidate");
            f.flush().expect("flush");
        }

        let dest_file = dest_dir.join("data.txt");
        let config = BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir,
            relative_path: std::path::Path::new("data.txt"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 1,
            reference_directories: &[],
            partial_dir: None,
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        let result = find_basis_file_with_config(&config);
        assert!(
            result.signature.is_some(),
            "a fuzzy basis must yield a signature (delta transfer), not EMPTY"
        );
        assert_eq!(
            result.basis_path.as_deref(),
            Some(dest_dir.join("data2.txt").as_path()),
            "the basis path must point at the fuzzy candidate"
        );
        assert_eq!(
            result.fnamecmp_type,
            protocol::FnameCmpType::Fuzzy(0),
            "a dest-dir fuzzy match is FNAMECMP_FUZZY + 0 (0x83)"
        );
        assert_eq!(
            result.xname.as_deref(),
            Some(b"data2.txt".as_slice()),
            "the xname is the basis basename only, not a path"
        );
    }

    /// #204: with the destination absent, a basis found in reference dir `j`
    /// (`--compare-dest`/`--copy-dest`/`--link-dest`) whose content differs is
    /// selected as a delta basis and tagged FNAMECMP_BASIS_DIR_LOW + j
    /// (`BasisDir(j)`), so ITEM_BASIS_TYPE_FOLLOWS + the index byte go on the
    /// wire - matching a real upstream generator - and NO xname follows.
    /// upstream: generator.c:1196, generator.c:2383-2385.
    #[test]
    fn reference_dir_basis_tagged_basis_dir_index() {
        use std::io::Write;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path().join("dest");
        std::fs::create_dir(&dest_dir).expect("mkdir dest");
        // Two reference dirs; the target lives only in the SECOND one, so the
        // emitted tag must be BasisDir(1), proving the index is threaded through
        // rather than hard-coded to 0.
        let ref0 = tmp.path().join("ref0");
        let ref1 = tmp.path().join("ref1");
        std::fs::create_dir(&ref0).expect("mkdir ref0");
        std::fs::create_dir(&ref1).expect("mkdir ref1");
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = fs::File::create(ref1.join("file.bin")).expect("create ref basis");
            f.write_all(&data).expect("write ref basis");
            f.flush().expect("flush");
        }

        let dest_file = dest_dir.join("file.bin");
        let reference_directories = vec![
            crate::config::ReferenceDirectory::new(
                crate::config::ReferenceDirectoryKind::Compare,
                ref0,
            ),
            crate::config::ReferenceDirectory::new(
                crate::config::ReferenceDirectoryKind::Compare,
                ref1.clone(),
            ),
        ];
        let config = BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir: &dest_dir,
            relative_path: std::path::Path::new("file.bin"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &reference_directories,
            partial_dir: None,
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        let result = find_basis_file_with_config(&config);
        assert!(
            result.signature.is_some(),
            "a reference-dir basis must yield a delta signature, not EMPTY"
        );
        assert_eq!(
            result.basis_path.as_deref(),
            Some(ref1.join("file.bin").as_path()),
            "the basis path must point at the reference-dir file"
        );
        assert_eq!(
            result.fnamecmp_type,
            protocol::FnameCmpType::BasisDir(1),
            "reference dir index 1 must be tagged FNAMECMP_BASIS_DIR_LOW + 1"
        );
        assert_eq!(
            result.fnamecmp_type.to_wire(),
            0x01,
            "BasisDir(1) encodes to the wire byte 0x01"
        );
        assert!(
            result.xname.is_none(),
            "a basis-dir tag is below FNAMECMP_FUZZY, so no xname follows"
        );
    }

    /// #205: a `-yy` fuzzy hit sourced from reference dir `k` must be tagged
    /// FNAMECMP_FUZZY + (k + 1) (`Fuzzy(k + 1)`; the dest dir is fuzzy-index 0)
    /// with the basis basename as the xname, so a real upstream peer reads the
    /// 0x84 tag plus the vstring. upstream: generator.c:937,984,2879-2882.
    #[test]
    fn reference_dir_fuzzy_tagged_fuzzy_index_with_xname() {
        use std::io::Write;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path().join("dest");
        std::fs::create_dir(&dest_dir).expect("mkdir dest");
        // Target "data.txt" is absent from dest and from the reference dir (so
        // the exact reference-dir basis does not fire); a same-suffix sibling
        // "data2.txt" sits in the single reference dir, making it the fuzzy hit
        // at fuzzy-index 1 (dest dir is 0).
        let ref_dir = tmp.path().join("ref");
        std::fs::create_dir(&ref_dir).expect("mkdir ref");
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = fs::File::create(ref_dir.join("data2.txt")).expect("create candidate");
            f.write_all(&data).expect("write candidate");
            f.flush().expect("flush");
        }

        let dest_file = dest_dir.join("data.txt");
        let reference_directories = vec![crate::config::ReferenceDirectory::new(
            crate::config::ReferenceDirectoryKind::Compare,
            ref_dir.clone(),
        )];
        let config = BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir: &dest_dir,
            relative_path: std::path::Path::new("data.txt"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 2,
            reference_directories: &reference_directories,
            partial_dir: None,
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        let result = find_basis_file_with_config(&config);
        assert!(
            result.signature.is_some(),
            "a reference-dir fuzzy basis must yield a delta signature, not EMPTY"
        );
        assert_eq!(
            result.basis_path.as_deref(),
            Some(ref_dir.join("data2.txt").as_path()),
            "the basis path must point at the reference-dir fuzzy candidate"
        );
        assert_eq!(
            result.fnamecmp_type,
            protocol::FnameCmpType::Fuzzy(1),
            "a reference-dir (index 0) fuzzy match is FNAMECMP_FUZZY + 1"
        );
        assert_eq!(
            result.fnamecmp_type.to_wire(),
            0x84,
            "Fuzzy(1) encodes to the wire byte 0x84"
        );
        assert_eq!(
            result.xname.as_deref(),
            Some(b"data2.txt".as_slice()),
            "the xname is the basis basename only, not a path"
        );
    }

    /// With `--fuzzy` off, the same layout finds no basis: the fuzzy candidate is
    /// never consulted, so the result is EMPTY (whole-file send) with no
    /// FNAMECMP_FUZZY advertisement. Guards the strict no-op when fuzzy is off.
    #[test]
    fn fuzzy_off_ignores_candidate() {
        use std::io::Write;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = fs::File::create(dest_dir.join("data.bak")).expect("create candidate");
            f.write_all(&data).expect("write candidate");
            f.flush().expect("flush");
        }

        let dest_file = dest_dir.join("data.txt");
        let config = BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir,
            relative_path: std::path::Path::new("data.txt"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: None,
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        let result = find_basis_file_with_config(&config);
        assert!(
            result.is_empty(),
            "fuzzy-off must not consult the candidate; result is a whole-file send"
        );
        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::Fname);
        assert!(result.xname.is_none());
    }

    /// Phase-2 redo must still send a checksum-based delta against the basis,
    /// not a whole-file literal resend. When a file fails its whole-file
    /// verification in phase 1, upstream re-queues it and regenerates the block
    /// signature with the FULL strong-checksum length rather than discarding the
    /// basis: `check_for_finished_files()` sets `csum_length = SUM_LENGTH` (16)
    /// around the redo `recv_generator()` call, and `sum_sizes_sqroot()` then
    /// takes the `csum_length == SUM_LENGTH` branch to emit a full-strength
    /// `s2length` instead of the phase-1 sqrt-reduced length.
    /// upstream: generator.c:3140 (`csum_length = SUM_LENGTH`),
    /// generator.c:835-836 (`s2length = max_s2length`), generator.c:3169
    /// (restore `SHORT_SUM_LENGTH`).
    ///
    /// The invariant this locks in: for an existing basis, the redo checksum
    /// length yields a non-EMPTY signature (a delta) whose strong sum is the
    /// full 16 bytes - never an EMPTY (whole-file) result and never the
    /// phase-1 short sum.
    #[test]
    fn phase2_redo_sends_full_checksum_delta_not_whole_file() {
        use std::io::Write;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        // The basis is the file present at the destination when the redo pass
        // runs (the receiver kept/committed it after phase 1). Size is chosen so
        // the phase-1 sqrt heuristic would pick a strong sum shorter than 16,
        // making the phase-2 upgrade to the full length observable.
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = fs::File::create(dest_dir.join("file.bin")).expect("create dest");
            f.write_all(&data).expect("write dest");
            f.flush().expect("flush");
        }

        let dest_file = dest_dir.join("file.bin");
        let make_config = |checksum_length: NonZeroU8| BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: &dest_file,
            dest_dir,
            relative_path: std::path::Path::new("file.bin"),
            target_size: data.len() as u64,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: None,
            protocol: ProtocolVersion::NEWEST,
            checksum_length,
            checksum_algorithm: SignatureAlgorithm::Md4,
            // Not --whole-file: the redo path must still search for a basis.
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        };

        let strong_len = |result: &BasisFileResult| -> u8 {
            result
                .signature
                .as_ref()
                .expect("redo must produce a delta signature, not a whole-file resend")
                .layout()
                .strong_sum_length()
                .get()
        };

        let phase1 =
            find_basis_file_with_config(&make_config(crate::receiver::PHASE1_CHECKSUM_LENGTH));
        let redo = find_basis_file_with_config(&make_config(crate::receiver::REDO_CHECKSUM_LENGTH));

        // Redo yields a real block signature (delta), never EMPTY (whole file).
        assert!(
            redo.signature.is_some(),
            "phase-2 redo must send a checksum-based delta, not a whole-file literal transfer"
        );
        assert_eq!(
            redo.fnamecmp_type,
            protocol::FnameCmpType::Fname,
            "the redo basis is the ordinary destination file (no wire basis-type byte)"
        );
        // The redo strong sum is the full 16 bytes, and never shorter than the
        // phase-1 sqrt-reduced length: this is the phase-2 collision-resistance
        // upgrade that lets the corrected delta pass verification.
        assert_eq!(
            strong_len(&redo),
            signature::block_size::MAX_SUM_LENGTH,
            "phase-2 redo must use the full strong-checksum length"
        );
        assert!(
            strong_len(&redo) >= strong_len(&phase1),
            "redo strong sum must not be shorter than the phase-1 signature"
        );
    }

    #[test]
    fn consecutive_match_cap_halves_strong_sum_length() {
        use std::io::Write;

        let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("basis.bin");
        {
            let mut f = fs::File::create(&path).expect("create");
            f.write_all(&data).expect("write");
            f.flush().expect("flush");
        }

        let strong_len = |cfg: SignatureGenerationConfig| -> u8 {
            generate_basis_signature(
                fast_io::open_basis_nofollow(&path).expect("open"),
                data.len() as u64,
                path.clone(),
                protocol::FnameCmpType::Fname,
                None,
                cfg,
            )
            .signature
            .as_ref()
            .expect("signature")
            .layout()
            .strong_sum_length()
            .get()
        };

        let base = SignatureGenerationConfig {
            ndx: 0,
            relative_name: std::path::Path::new("a.bin"),
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            compat_flags: None,
            block_size: None,
        };

        // No flags -> full length (byte-identical to upstream).
        assert_eq!(strong_len(base), 16);

        // Iron invariant: flags WITHOUT the private CAP bit never shrink it,
        // even a rich set of standard flags.
        let no_cap = protocol::CompatibilityFlags::INC_RECURSE
            | protocol::CompatibilityFlags::SAFE_FILE_LIST
            | protocol::CompatibilityFlags::CHECKSUM_SEED_FIX;
        assert_eq!(
            strong_len(SignatureGenerationConfig {
                ndx: 0,
                relative_name: std::path::Path::new("a.bin"),
                compat_flags: Some(no_cap),
                block_size: None,
                ..base
            }),
            16
        );

        // CAP present in the mutual flags -> halved. This is the ONLY input
        // that shrinks the strong-sum length.
        let with_cap = protocol::CompatibilityFlags::INC_RECURSE
            | protocol::CompatibilityFlags::CONSECUTIVE_MATCH;
        assert_eq!(
            strong_len(SignatureGenerationConfig {
                ndx: 0,
                relative_name: std::path::Path::new("a.bin"),
                compat_flags: Some(with_cap),
                block_size: None,
                ..base
            }),
            8,
            "CAP_CONSECUTIVE_MATCH must halve the strong-sum length"
        );
    }

    #[test]
    fn s2length_capped_by_negotiated_digest_length() {
        use std::io::Write;
        use std::num::NonZeroU32;

        // WHY: `sum_head.s2length` and every per-block strong sum go on the wire.
        // Upstream caps s2length to `max_s2length = MIN(SUM_LENGTH, xfer_sum_len)`
        // (generator.c:802), so a short negotiated digest bounds the strong-sum
        // width. A larger s2length would make oc write a zero-padded sum wider
        // than the sender's checksum, desyncing the block-checksum stream.
        //
        // `phase_len` is the phase indicator: SHORT_SUM_LENGTH (2) for phase 1,
        // MAX_SUM_LENGTH (16) for the phase-2 redo.
        let sig = |file_size: u64,
                   block: Option<NonZeroU32>,
                   phase_len: u8,
                   algo: SignatureAlgorithm|
         -> u8 {
            let data: Vec<u8> = (0..file_size).map(|i| (i % 251) as u8).collect();
            let tmp = tempfile::tempdir().expect("tempdir");
            let path = tmp.path().join("basis.bin");
            {
                let mut f = fs::File::create(&path).expect("create");
                f.write_all(&data).expect("write");
                f.flush().expect("flush");
            }
            let cfg = SignatureGenerationConfig {
                ndx: 0,
                relative_name: std::path::Path::new("a.bin"),
                protocol: ProtocolVersion::NEWEST,
                checksum_length: NonZeroU8::new(phase_len).unwrap(),
                checksum_algorithm: algo,
                compat_flags: None,
                block_size: None,
            };
            let params = SignatureLayoutParams::new(
                file_size,
                block,
                ProtocolVersion::NEWEST,
                cfg.checksum_length,
            );
            let uncapped = calculate_signature_layout(params)
                .expect("layout")
                .strong_sum_length()
                .get();
            let capped = generate_basis_signature(
                fast_io::open_basis_nofollow(&path).expect("open"),
                file_size,
                path.clone(),
                protocol::FnameCmpType::Fname,
                None,
                cfg,
            )
            .signature
            .as_ref()
            .expect("signature")
            .layout()
            .strong_sum_length()
            .get();
            let digest_cap = algo.digest_len() as u8;
            assert!(
                capped <= digest_cap,
                "s2length {capped} exceeds negotiated digest {digest_cap} \
                 (file={file_size}, phase_len={phase_len}, uncapped={uncapped})"
            );
            // Wide digests (>= MAX_SUM_LENGTH): the cap must be a strict no-op so
            // the SumHead stays byte-identical to upstream. Any short digest can
            // only shrink, never grow, the length.
            if digest_cap >= 16 {
                assert_eq!(
                    capped, uncapped,
                    "16-byte digest must leave s2length unchanged \
                     (file={file_size}, phase_len={phase_len})"
                );
            }
            capped
        };

        // Default 16-byte digests: byte-identical to upstream. Phase-2 pins 16;
        // phase-1 tracks the heuristic. The helper asserts capped == uncapped.
        assert_eq!(sig(4096, None, 16, SignatureAlgorithm::Md4), 16);
        sig(64 * 1024 * 1024, None, 2, SignatureAlgorithm::Md4);
        assert_eq!(
            sig(4096, None, 16, SignatureAlgorithm::Xxh3_128 { seed: 0 }),
            16
        );

        // Short 8-byte digest (XXH64 / XXH3-64): the cap actually reduces
        // s2length. The phase-2 redo computes MAX_SUM_LENGTH (16) uncapped, so
        // the negotiated digest bounds it to 8 - the case that would otherwise
        // put a zero-padded 16-byte strong sum on the wire.
        let xxh64 = SignatureAlgorithm::Xxh64 { seed: 0 };
        let xxh3_64 = SignatureAlgorithm::Xxh3 { seed: 0 };
        assert_eq!(
            sig(4096, None, 16, xxh64),
            8,
            "phase-2 redo must cap s2length at the 8-byte XXH64 digest"
        );
        assert_eq!(
            sig(256 * 1024 * 1024, None, 16, xxh3_64),
            8,
            "phase-2 redo on a large file must cap at the 8-byte XXH3-64 digest"
        );

        // Sweep file and block sizes: the wire s2length never exceeds the
        // negotiated digest for a short checksum, at any layout (asserted inside
        // the `sig` helper).
        for size in [512u64, 4096, 1 << 20, 1 << 24, 1 << 28] {
            for block in [None, NonZeroU32::new(700), NonZeroU32::new(8192)] {
                sig(size, block, 2, xxh64);
                sig(size, block, 16, xxh3_64);
            }
        }
    }

    /// upstream: generator.c:811-812 - `if (block_size) blength = block_size;`.
    /// The generator is the side that sizes the blocks it checksums, so the
    /// value has to reach `generate_basis_signature`, not merely be parsed.
    /// Without a fixture that CHANGES the block length this assertion would be
    /// vacuous, so it pins both halves: the requested length is used, and a
    /// `None` request still selects the square-root heuristic (700 here).
    #[test]
    fn block_size_reaches_the_generated_signature() {
        const SIZE: usize = 4096;
        let data: Vec<u8> = (0..SIZE).map(|i| ((i * 31 + 7) % 256) as u8).collect();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("basis.bin");
        fs::write(&path, &data).expect("write basis");

        let sign = |block_size: Option<NonZeroU32>| {
            let cfg = SignatureGenerationConfig {
                ndx: 0,
                relative_name: std::path::Path::new("a.bin"),
                protocol: ProtocolVersion::NEWEST,
                checksum_length: NonZeroU8::new(16).unwrap(),
                checksum_algorithm: SignatureAlgorithm::Md4,
                compat_flags: None,
                block_size,
            };
            generate_basis_signature(
                fast_io::open_basis_nofollow(&path).expect("open basis"),
                SIZE as u64,
                path.clone(),
                protocol::FnameCmpType::Fname,
                None,
                cfg,
            )
            .signature
            .expect("signature")
        };

        let heuristic = sign(None);
        assert_eq!(
            heuristic.layout().block_length().get(),
            700,
            "no -B must keep upstream's BLOCK_SIZE default (rsync.h:25)",
        );

        let requested = sign(NonZeroU32::new(2048));
        assert_eq!(
            requested.layout().block_length().get(),
            2048,
            "-B 2048 must displace the heuristic",
        );
        assert_eq!(
            requested.blocks().len(),
            2,
            "4096 bytes at 2048 is exactly two blocks",
        );
    }

    /// Builds a `BasisFileConfig` targeting `dest_dir/file.bin` with an
    /// optional `--inplace --backup` spec, for the delta-backup pin tests.
    fn inplace_backup_test_config<'a>(
        dest_file: &'a std::path::Path,
        dest_dir: &'a std::path::Path,
        rel: &'a std::path::Path,
        target_size: u64,
        whole_file: bool,
        inplace_backup: Option<InplaceBackupSpec<'a>>,
    ) -> BasisFileConfig<'a> {
        BasisFileConfig {
            #[cfg(unix)]
            sandbox: None,
            ndx: 0,
            file_path: dest_file,
            dest_dir,
            relative_path: rel,
            target_size,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: None,
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file,
            compat_flags: None,
            block_size: None,
            inplace_backup,
        }
    }

    /// `--inplace --backup` delta path (upstream: generator.c:2806-2825): with
    /// the spec set and the destination present, the basis selection must
    /// create the pre-image copy, select IT as the basis, and tag the result
    /// `FNAMECMP_BACKUP` (0x82) so the sender clears `updating_basis_file`
    /// (sender.c:688-689) and may match blocks in any order.
    #[test]
    fn inplace_backup_spec_retags_fname_basis_as_backup_and_creates_the_copy() {
        use std::ffi::OsString;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        let dest_file = dest_dir.join("file.bin");
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        fs::write(&dest_file, &data).expect("write dest");

        let backup_config = crate::disk_commit::BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_dir.to_path_buf(),
            backup_dir: None,
            suffix: OsString::from("~"),
        };
        let spec = InplaceBackupSpec::new(&backup_config, crate::disk_commit::BackupEnv::default());
        let rel = std::path::Path::new("file.bin");
        let config = inplace_backup_test_config(
            &dest_file,
            dest_dir,
            rel,
            data.len() as u64,
            false,
            Some(spec),
        );

        let result = find_basis_file_with_config(&config);

        let backup_path = dest_dir.join("file.bin~");
        assert_eq!(
            result.fnamecmp_type,
            protocol::FnameCmpType::Backup,
            "the delta basis must be tagged FNAMECMP_BACKUP (0x82 on the wire)"
        );
        assert_eq!(
            result.basis_path.as_deref(),
            Some(backup_path.as_path()),
            "the basis must be the backup copy, not the destination being rewritten"
        );
        assert!(result.signature.is_some(), "a real signature must be sent");
        assert!(result.xname.is_none(), "FNAMECMP_BACKUP carries no xname");
        assert_eq!(
            fs::read(&backup_path).expect("backup exists"),
            data,
            "the backup must hold the pristine pre-image"
        );
        let notice = result.backup_notice.expect("notice for the INFO line");
        assert_eq!(notice.original, PathBuf::from("file.bin"));
        assert_eq!(notice.backup, PathBuf::from("file.bin~"));

        // The basis stays pristine even after the destination is rewritten -
        // exactly why matched blocks may be read in any order mid-overwrite.
        fs::write(&dest_file, b"overwritten in place").expect("rewrite dest");
        assert_eq!(
            fs::read(&backup_path).expect("backup still readable"),
            data,
            "rewriting the destination must not disturb the selected basis"
        );
    }

    /// Negative control: without the spec (plain `--inplace`, or `--backup`
    /// without `--inplace`, or the redo pass), the destination basis keeps
    /// `FNAMECMP_FNAME` and no backup file appears - matching upstream, where
    /// the branch is gated on `inplace && make_backups > 0` (generator.c:2806).
    #[test]
    fn without_the_spec_the_dest_basis_stays_fname_and_no_backup_is_made() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        let dest_file = dest_dir.join("file.bin");
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        fs::write(&dest_file, &data).expect("write dest");

        let rel = std::path::Path::new("file.bin");
        let config =
            inplace_backup_test_config(&dest_file, dest_dir, rel, data.len() as u64, false, None);

        let result = find_basis_file_with_config(&config);

        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::Fname);
        assert_eq!(result.basis_path.as_deref(), Some(dest_file.as_path()));
        assert!(result.backup_notice.is_none());
        assert!(
            !dest_dir.join("file.bin~").exists(),
            "no backup may be created without the inplace-backup spec"
        );
    }

    /// `--whole-file` wins over the spec: upstream's whole-file/read-batch
    /// branch backs up via `copy_file()` on the RECEIVE side of oc's split
    /// (the disk thread's `make_inplace_backup`) and keeps `FNAMECMP_FNAME`
    /// (generator.c:2762-2768), so basis selection must return EMPTY and must
    /// not create the copy here.
    #[test]
    fn whole_file_short_circuit_wins_over_inplace_backup_spec() {
        use std::ffi::OsString;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        let dest_file = dest_dir.join("file.bin");
        fs::write(&dest_file, b"whole-file pre-image").expect("write dest");

        let backup_config = crate::disk_commit::BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_dir.to_path_buf(),
            backup_dir: None,
            suffix: OsString::from("~"),
        };
        let spec = InplaceBackupSpec::new(&backup_config, crate::disk_commit::BackupEnv::default());
        let rel = std::path::Path::new("file.bin");
        let config = inplace_backup_test_config(&dest_file, dest_dir, rel, 20, true, Some(spec));

        let result = find_basis_file_with_config(&config);

        assert!(result.is_empty(), "whole_file must yield no basis at all");
        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::Fname);
        assert!(
            !dest_dir.join("file.bin~").exists(),
            "the whole-file backup belongs to the disk thread, not basis selection"
        );
    }

    /// A missing destination never reaches the delta-backup branch: upstream's
    /// condition sits after `do_open_checklinks(fnamecmp)` succeeded, and a
    /// missing dest takes `pretend_missing` (generator.c:2789-2804). No backup
    /// file may appear.
    #[test]
    fn missing_dest_with_spec_yields_empty_and_no_backup() {
        use std::ffi::OsString;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest_dir = tmp.path();
        let dest_file = dest_dir.join("absent.bin");

        let backup_config = crate::disk_commit::BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_dir.to_path_buf(),
            backup_dir: None,
            suffix: OsString::from("~"),
        };
        let spec = InplaceBackupSpec::new(&backup_config, crate::disk_commit::BackupEnv::default());
        let rel = std::path::Path::new("absent.bin");
        let config = inplace_backup_test_config(&dest_file, dest_dir, rel, 16, false, Some(spec));

        let result = find_basis_file_with_config(&config);

        assert!(result.is_empty());
        assert!(
            !dest_dir.join("absent.bin~").exists(),
            "nothing to back up when the destination does not exist"
        );
    }

    /// Opens a sandbox on `dest/`, then replaces `dest/a` with a symlink to
    /// `outside/`, which holds a bait basis `f`. Returns the sandbox.
    #[cfg(unix)]
    fn sandbox_then_swap(root: &std::path::Path) -> fast_io::DirSandbox {
        let dest = root.join("dest");
        let outside = root.join("outside");
        fs::create_dir_all(dest.join("a")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("f"), vec![7u8; 4096]).unwrap();
        let sandbox = fast_io::DirSandbox::open_root(&dest).unwrap();
        fs::remove_dir(dest.join("a")).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("a")).unwrap();
        sandbox
    }

    #[cfg(unix)]
    fn exact_basis_config<'a>(
        dest_dir: &'a std::path::Path,
        file_path: &'a std::path::Path,
        relative_path: &'a std::path::Path,
        sandbox: Option<&'a fast_io::DirSandbox>,
    ) -> BasisFileConfig<'a> {
        BasisFileConfig {
            sandbox,
            ndx: 0,
            file_path,
            dest_dir,
            relative_path,
            target_size: 4096,
            target_mtime: 0,
            fuzzy_level: 0,
            reference_directories: &[],
            partial_dir: None,
            protocol: ProtocolVersion::NEWEST,
            checksum_length: NonZeroU8::new(16).unwrap(),
            checksum_algorithm: SignatureAlgorithm::Md4,
            whole_file: false,
            compat_flags: None,
            block_size: None,
            inplace_backup: None,
        }
    }

    /// upstream: syscall.c:4416-4433 held_dfd_for() - the exact basis opens
    /// beneath the destination the receiver entered, so a parent swapped for
    /// a symlink after entry cannot feed an outside file back as delta basis.
    #[cfg(unix)]
    #[test]
    fn exact_basis_under_a_swapped_parent_is_not_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = sandbox_then_swap(tmp.path());
        let dest = tmp.path().join("dest");
        let file_path = dest.join("a/f");
        let rel = std::path::Path::new("a/f");
        let result = find_basis_file_with_config(&exact_basis_config(
            &dest,
            &file_path,
            rel,
            Some(&sandbox),
        ));
        assert!(
            result.basis_path.is_none(),
            "the generator signed a basis reached through the swapped parent"
        );
    }

    /// Non-vacuity: the same nested basis opens when its parent is a real
    /// in-tree directory, and through an in-tree directory symlink
    /// (`symlink-dirlink-basis.test` test 1).
    #[cfg(unix)]
    #[test]
    fn exact_basis_opens_beneath_the_sandbox_through_in_tree_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir_all(dest.join("real")).unwrap();
        fs::write(dest.join("real/f"), vec![7u8; 4096]).unwrap();
        std::os::unix::fs::symlink("real", dest.join("link")).unwrap();
        let sandbox = fast_io::DirSandbox::open_root(&dest).unwrap();
        for rel in ["real/f", "link/f"] {
            let rel = std::path::Path::new(rel);
            let file_path = dest.join(rel);
            let result = find_basis_file_with_config(&exact_basis_config(
                &dest,
                &file_path,
                rel,
                Some(&sandbox),
            ));
            assert_eq!(
                result.basis_path.as_deref(),
                Some(file_path.as_path()),
                "{rel:?}"
            );
        }
    }

    // WHY: upstream consults the reference dirs and the fuzzy search only
    // while the destination is missing (generator.c:2629,2657). One that
    // exists but does not open is reported and requested whole (:2789-2803);
    // quietly signing another basis instead hides the unreadable file from
    // the operator and changes what goes over the wire.
    #[cfg(unix)]
    #[test]
    fn unopenable_destination_is_requested_whole_without_another_basis() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        let alt = tmp.path().join("alt");
        fs::create_dir(&dest).unwrap();
        fs::create_dir(&alt).unwrap();
        let file_path = dest.join("f");
        for path in [file_path.clone(), dest.join("f.old"), alt.join("f")] {
            fs::write(path, vec![7u8; 4096]).unwrap();
        }
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            fs::File::open(&file_path).is_err(),
            "precondition: a mode-000 file must not open; run this test as a non-root user"
        );
        let reference_directories = [ReferenceDirectory::new(
            crate::config::ReferenceDirectoryKind::Link,
            alt.clone(),
        )];
        let mut config = exact_basis_config(&dest, &file_path, std::path::Path::new("f"), None);
        config.fuzzy_level = 1;
        config.reference_directories = &reference_directories;

        let result = find_basis_file_with_config(&config);
        assert!(result.signature.is_none(), "no block sums: a whole file");
        assert!(result.basis_path.is_none(), "got {:?}", result.basis_path);
        assert_eq!(result.fnamecmp_type, protocol::FnameCmpType::Fname);
        assert_eq!(
            result.open_failure.as_ref().map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied)
        );

        // Non-vacuity: with the destination gone, the same request takes the
        // reference dir's file and has nothing to report.
        fs::remove_file(&file_path).unwrap();
        let result = find_basis_file_with_config(&config);
        assert_eq!(result.basis_path.as_deref(), Some(alt.join("f").as_path()));
        assert!(result.open_failure.is_none());
    }
}
