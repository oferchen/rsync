//! # Overview
//!
//! Implements local filesystem copies, where both source and destination are
//! local paths. The module constructs
//! [`LocalCopyPlan`] values from CLI-style operands and executes them while
//! preserving permissions, timestamps, and optional ownership metadata via
//! [`metadata`].
//!
//! # Design
//!
//! - [`LocalCopyPlan`] encapsulates parsed operands and exposes
//!   [`LocalCopyPlan::execute`] for performing the copy.
//! - [`LocalCopyError`] mirrors upstream exit codes so higher layers can render
//!   canonical diagnostics.
//! - [`LocalCopyOptions`] configures behaviours such as deleting destination
//!   entries that are absent from the source when `--delete` is requested,
//!   pruning excluded entries when `--delete-excluded` is enabled, or
//!   preserving ownership/group metadata when `--owner`/`--group` are supplied.
//! - Helper functions preserve metadata after content writes, matching upstream
//!   rsync's ordering and covering regular files, directories, symbolic links,
//!   FIFOs, and device nodes when the caller enables the corresponding options.
//!   Hard linked files are reproduced as hard links in the destination when the
//!   platform exposes inode identifiers, and optional sparse handling skips
//!   zero-filled regions when requested so destination files retain holes present
//!   in the source.
//!
//! # Invariants
//!
//! - Plans never mutate their source list after construction.
//! - Copy operations create parent directories before writing files or links.
//! - Metadata application occurs after file contents are written.
//!
//! # Examples
//!
//! ```
//! use engine::local_copy::LocalCopyPlan;
//! use std::ffi::OsString;
//!
//! # let temp = tempfile::tempdir().unwrap();
//! # let source = temp.path().join("source.txt");
//! # let dest = temp.path().join("dest.txt");
//! # std::fs::write(&source, b"data").unwrap();
//! # std::fs::write(&dest, b"").unwrap();
//! let operands = vec![OsString::from("source.txt"), OsString::from("dest.txt")];
//! let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
//! # let operands = vec![source.into_os_string(), dest.into_os_string()];
//! # let plan = LocalCopyPlan::from_operands(&operands).unwrap();
//! let summary = plan.execute().expect("copy succeeds");
//! assert_eq!(summary.files_copied(), 1);
//! ```

mod alt_basis;
pub mod buffer_pool;
pub mod clonefile;
mod context;
#[cfg(test)]
mod debug_del;
#[cfg(test)]
mod debug_deltasum;
#[cfg(test)]
mod debug_flist;
#[cfg(test)]
mod debug_recv;
#[cfg(test)]
mod debug_send;
mod deferred_sync;
pub mod deletion;
mod dir_merge;
mod error;
mod executor;
mod filter_program;
mod hard_links;
mod metadata_sync;
mod operands;
mod options;
mod overrides;
pub mod pipelined_state;
mod plan;
pub mod win_copy;
mod wire_tally;
#[cfg(all(unix, feature = "xattr"))]
pub mod xattr_reread;

pub use alt_basis::{anchored_basis_dir_warning, check_alt_basis_dir_at};
pub use buffer_pool::{
    BorrowedBufferGuard, BufferAllocator, BufferGuard, BufferPool, BufferPoolStats,
    DEFAULT_BUFFER_POOL_BLOCK_SIZE, DEFAULT_BYTE_BUDGET, DefaultAllocator, GlobalBufferPoolConfig,
    MAX_BUFFER_POOL_BLOCK_SIZE, PageAlignedBufferGuard, PageAlignedBufferPool, ThroughputTracker,
    global_buffer_pool, init_global_buffer_pool,
};
pub use deferred_sync::{DeferredSync, SyncStrategy};

pub use plan::{
    CopyMethodKind, FileTypeTotals, LocalCopyAction, LocalCopyChangeSet, LocalCopyExecution,
    LocalCopyFileKind, LocalCopyMetadata, LocalCopyPlan, LocalCopyProgress, LocalCopyRecord,
    LocalCopyRecordHandler, LocalCopyReport, LocalCopySummary, TimeChange,
};

pub use options::{
    BuilderError, DeleteTiming, LocalCopyOptions, LocalCopyOptionsBuilder, ReferenceDirectory,
    ReferenceDirectoryKind,
};

pub use error::{
    DestinationConflict, DestinationEntry, LocalCopyArgumentError, LocalCopyError,
    LocalCopyErrorKind, LocalCopySide, upstream_io_error,
};

#[cfg(test)]
pub(crate) use plan::FilterOutcome;

pub(crate) use wire_tally::WireTally;
pub use wire_tally::WireTotals;

pub(crate) use context::DataMover;
#[cfg(unix)]
use context::DeletePassDir;
pub(crate) use context::{
    CopyContext, CopyOutcome, CreatedEntryKind, DeferredUpdate, DelayedLeader, DeltaBasis,
    EntryParent, FinalizeMetadataParams, InplaceBackup, MATCHED_NONE, MetadataPathContext,
    OwnedPathContext, RemovalParentError, SourceAttrs, StartDir,
};

#[allow(unused_imports)] // REASON: convenience re-export; not all items used in every module
pub(crate) use dir_merge::{
    FilterParseError, MergeFileOrigin, MergeFileRegistry, NestedDirMerge, ParsedFilterDirective,
    apply_dir_merge_rule_defaults, dir_merge_file_present, filter_program_local_error,
    load_dir_merge_rules_recursive, parse_filter_directive_line, resolve_dir_merge_path,
};

pub(crate) use executor::*;
pub use executor::{
    BackupCopyError, BackupCopyStep, BackupDirCache, DestinationWriteGuard, PartialFileManager,
    PartialMode, SparseDetectStrategy, SparseDetector, SparseReader, SparseRegion,
    compute_backup_path, copy_pre_image_to_backup, create_backup_dir_parents,
    refuse_backup_over_directory, remove_existing_destination, remove_incomplete_destination,
    trace_make_backup_copy, trace_make_backup_device, trace_make_backup_hlink,
    trace_make_backup_rename, trace_make_backup_symlink,
};

pub(crate) use hard_links::HardLinkTracker;
pub use hard_links::{HardlinkApplyResult, HardlinkApplyTracker};

pub(crate) use metadata_sync::map_metadata_error;

#[cfg(all(any(unix, windows), feature = "xattr"))]
pub(crate) use metadata_sync::xattrs_differ;

#[cfg(all(any(unix, windows), feature = "acl"))]
pub(crate) use metadata_sync::{
    FakeSuperSides, apply_source_acls_if_requested, sync_acls_if_requested,
};

#[cfg(all(windows, feature = "acl"))]
pub(crate) use metadata_sync::windows_acl_differs;

#[cfg(all(unix, feature = "xattr"))]
pub(crate) use metadata_sync::{
    ensure_fake_super_source_stat, store_effective_fake_super_if_requested,
};
pub(crate) use metadata_sync::{fake_super_destination_stat, fake_super_source_stat};

#[cfg(all(unix, feature = "xattr"))]
pub(crate) use metadata_sync::sync_xattrs_if_requested;

#[cfg(all(unix, feature = "xattr"))]
pub(crate) use metadata_sync::sync_nfsv4_acls_if_requested;

pub(crate) use operands::{
    DestinationSpec, SourceSpec, operand_is_remote, relative_operand_change_dir_failure,
};
pub use operands::{
    dot_dir_operand_dir, excluded_operand_is_skipped, files_from_base_failure,
    operand_change_dir_failure, operand_parent_change_dir_failure,
};

pub use filter_program::{
    DirMergeEnforcedKind, DirMergeOptions, DirMergeRule, FilterProgram, FilterProgramEntry,
    FilterProgramError,
};

#[cfg(test)]
pub(crate) use filter_program::{FilterContext, FilterSegment};

use std::sync::atomic::AtomicUsize;

const COPY_BUFFER_SIZE: usize = 128 * 1024;

/// Buffer size for files smaller than 64 KB (8 KB).
const ADAPTIVE_BUFFER_TINY: usize = 8 * 1024;
/// Buffer size for files in the 64 KB .. 1 MB range (32 KB).
const ADAPTIVE_BUFFER_SMALL: usize = 32 * 1024;
/// Buffer size for files in the 1 MB .. 64 MB range (128 KB).
const ADAPTIVE_BUFFER_MEDIUM: usize = 128 * 1024;
/// Buffer size for files in the 64 MB .. 256 MB range (512 KB).
const ADAPTIVE_BUFFER_LARGE: usize = 512 * 1024;
/// Buffer size for files 256 MB and larger (1 MB).
///
/// Reduces syscall count on the read/write fallback path when
/// `copy_file_range` is unavailable. For a 1 GB file this means 1024
/// read+write pairs instead of 2048 with a 512 KB buffer.
const ADAPTIVE_BUFFER_HUGE: usize = 1024 * 1024;

/// File-size threshold below which [`ADAPTIVE_BUFFER_TINY`] is used (64 KB).
const ADAPTIVE_THRESHOLD_TINY: u64 = 64 * 1024;
/// File-size threshold below which [`ADAPTIVE_BUFFER_SMALL`] is used (1 MB).
const ADAPTIVE_THRESHOLD_SMALL: u64 = 1024 * 1024;
/// File-size threshold below which [`ADAPTIVE_BUFFER_MEDIUM`] is used (64 MB).
const ADAPTIVE_THRESHOLD_MEDIUM: u64 = 64 * 1024 * 1024;
/// File-size threshold below which [`ADAPTIVE_BUFFER_LARGE`] is used (256 MB).
const ADAPTIVE_THRESHOLD_LARGE: u64 = 256 * 1024 * 1024;

/// Selects an I/O buffer size appropriate for the given file size.
///
/// The returned size balances memory consumption against throughput:
///
/// | File size          | Buffer size |
/// |--------------------|-------------|
/// | < 64 KB            | 8 KB        |
/// | 64 KB .. < 1 MB    | 32 KB       |
/// | 1 MB .. < 64 MB    | 128 KB      |
/// | 64 MB .. < 256 MB  | 512 KB      |
/// | >= 256 MB          | 1 MB        |
#[must_use]
pub(crate) const fn adaptive_buffer_size(file_size: u64) -> usize {
    if file_size < ADAPTIVE_THRESHOLD_TINY {
        ADAPTIVE_BUFFER_TINY
    } else if file_size < ADAPTIVE_THRESHOLD_SMALL {
        ADAPTIVE_BUFFER_SMALL
    } else if file_size < ADAPTIVE_THRESHOLD_MEDIUM {
        ADAPTIVE_BUFFER_MEDIUM
    } else if file_size < ADAPTIVE_THRESHOLD_LARGE {
        ADAPTIVE_BUFFER_LARGE
    } else {
        ADAPTIVE_BUFFER_HUGE
    }
}

static NEXT_TEMP_FILE_ID: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
const CROSS_DEVICE_ERROR_CODE: i32 = 18;

#[cfg(windows)]
const CROSS_DEVICE_ERROR_CODE: i32 = 17;

#[cfg(not(any(unix, windows)))]
const CROSS_DEVICE_ERROR_CODE: i32 = 18;

/// Collapses `.` and `..` components in `path` purely lexically, without
/// touching the filesystem. A leading `..` that cannot be cancelled is
/// preserved so the path stays valid relative to its anchor.
///
/// Used when resolving relative `--link-dest` / `--copy-dest` / `--compare-dest`
/// candidates so they resolve even when an intermediate directory (e.g. a
/// not-yet-created dry-run destination) is absent from disk.
///
/// Delegates to `filters::collapse_dot_dot_dirs`, the single implementation of
/// upstream's `clean_fname(name, CFN_COLLAPSE_DOT_DOT_DIRS)` rule.
/// upstream: util1.c clean_fname() CFN_COLLAPSE_DOT_DOT_DIRS
pub(crate) fn lexically_normalize(path: &std::path::Path) -> std::path::PathBuf {
    filters::collapse_dot_dot_dirs(path)
}

/// Names a source operand the way upstream's sender diagnostics name it: with
/// the working directory in front, so a relative operand is reported by its
/// absolute path.
///
/// Upstream arrives at that string in two steps. `send_file_list()` splits each
/// operand into a `dir`/`fn` pair and `change_pathname()`s into `dir` before the
/// `scan_link_stat()` at `flist.c:3030`, which appends onto the `curr_dir` *string*
/// and cleans it lexically - it never re-reads the path from the kernel, so a
/// symlinked component keeps the spelling the operator typed. `full_fname()`
/// then prefixes the surviving relative `fn` with `curr_dir` before quoting it:
///
/// ```text
/// if (*fn == '/')
///         p1 = p2 = "";
/// else {
///         p1 = curr_dir + module_dirlen;
///         for (p2 = p1; *p2 == '/'; p2++) {}
///         if (*p2)
///                 p2 = "/";
/// }
/// ```
///
/// `fn` is a single component, so joining the working directory onto the whole
/// operand and collapsing `.`/`..` lexically reproduces both steps at once. A
/// local copy is never a daemon server, so `module_dirlen` is 0 and the prefix
/// is the whole working directory.
///
/// An operand that already carries a root is returned unchanged, which is what
/// upstream's `*fn == '/'` branch and its `p1`/`p2` branch both produce for it.
///
/// ⚠ That arm must be spelled explicitly and must use
/// [`Path::has_root`](std::path::Path::has_root), NOT `Path::is_absolute` and
/// NOT the join alone. Upstream tests a leading BYTE (`*fn == '/'`,
/// `util1.c:1662`), a question about the spelling. `is_absolute()` asks a
/// different question - "is this absolute on THIS host" - and on Windows a
/// rooted but prefixless `/no/such/entry` has no drive, so it answers `false`.
/// Relying on `join` to leave such an operand alone has the same defect from
/// the other side: `Path::join` keeps the working directory's DRIVE and
/// replaces only the root, yielding `D:\no\such\entry` for an operand upstream
/// would have printed verbatim. `has_root()` is `is_absolute()` on Unix and is
/// true for `/no/such/entry` on Windows, so it says only what the C says.
///
/// # Upstream Reference
///
/// - `util1.c:1650-1681` - `full_fname()`; `:1662` is the
///   leading-slash test this arm mirrors.
/// - `flist.c:3006-3030` - the `dir`/`fn` split and the
///   `change_pathname()` that makes `curr_dir` the operand's parent before
///   `scan_link_stat()` runs.
pub(crate) fn operand_diagnostic_name(path: &std::path::Path) -> std::path::PathBuf {
    if path.has_root() {
        // Still collapsed, never re-anchored. On Unix this is exactly what the
        // join below already produced for a rooted operand, so the arm changes
        // nothing there; it exists to keep Windows from prefixing a drive.
        return lexically_normalize(path);
    }
    let Ok(working_dir) = std::env::current_dir() else {
        // upstream keeps `curr_dir` in a global it can always read; with no
        // working directory to anchor against, the operand as given is the only
        // name left to report.
        return path.to_path_buf();
    };
    lexically_normalize(&working_dir.join(path))
}

/// Names a `change_dir` target the way upstream's `full_fname()` does.
///
/// Unlike [`operand_diagnostic_name`], nothing is cleaned: `change_pathname()`
/// hands `full_fname()` the raw `dir` half of the operand, so `src/./x/..`
/// prints as typed after the working directory.
///
/// upstream: `util1.c:1662-1677` - `p1` is `curr_dir`, `p2` is `/` unless
/// `curr_dir` is all slashes, and a rooted name gets neither.
pub(crate) fn change_dir_diagnostic_name(dir: &std::path::Path) -> std::path::PathBuf {
    if dir.has_root() {
        return dir.to_path_buf();
    }
    let Ok(working_dir) = std::env::current_dir() else {
        return dir.to_path_buf();
    };
    let mut name = working_dir.into_os_string();
    if !name.as_encoded_bytes().iter().all(|&byte| byte == b'/') {
        name.push("/");
    }
    name.push(dir.as_os_str());
    std::path::PathBuf::from(name)
}

#[cfg(test)]
pub(crate) fn with_hard_link_override<F, R>(override_fn: F, action: impl FnOnce() -> R) -> R
where
    F: Fn(&std::path::Path, &std::path::Path) -> std::io::Result<()> + 'static,
{
    overrides::with_hard_link_override(override_fn, action)
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn with_alt_basis_open_hook<F, R>(hook: F, action: impl FnOnce() -> R) -> R
where
    F: Fn(&std::path::Path) + 'static,
{
    overrides::with_alt_basis_open_hook(hook, action)
}

#[cfg(test)]
pub(crate) fn with_content_copy_hook<F, R>(hook: F, action: impl FnOnce() -> R) -> R
where
    F: Fn(&std::path::Path) + 'static,
{
    overrides::with_content_copy_hook(hook, action)
}

#[cfg(test)]
pub(crate) fn with_device_id_override<F, R>(override_fn: F, action: impl FnOnce() -> R) -> R
where
    F: Fn(&std::path::Path, Option<u64>) -> Option<u64> + 'static,
{
    overrides::with_device_id_override(override_fn, action)
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn with_backup_rename_override<F, R>(override_fn: F, action: impl FnOnce() -> R) -> R
where
    F: Fn(&std::path::Path, &std::path::Path) -> Option<std::io::Result<()>> + 'static,
{
    overrides::with_backup_rename_override(override_fn, action)
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn with_refused_backup_close<R>(action: impl FnOnce() -> R) -> R {
    overrides::with_refused_backup_close(action)
}

#[cfg(test)]
pub(crate) fn with_refused_output_length<R>(action: impl FnOnce() -> R) -> R {
    overrides::with_refused_output_length(action)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "filter_program_internal_tests.rs"]
mod filter_program_internal_tests;

#[cfg(test)]
#[path = "clean_fname_collapse_tests.rs"]
mod clean_fname_collapse_tests;

#[cfg(test)]
pub(crate) mod test_support {
    #[allow(unused_imports)]
    pub(crate) use super::executor::take_fsync_call_count;
    pub(crate) use ::test_support::create_tempdir;
}
