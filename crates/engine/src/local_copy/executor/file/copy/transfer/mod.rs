//! File transfer orchestration for the local copy executor.
//!
//! This module coordinates the transfer of a single file from source to
//! destination, encompassing skip detection, append-mode resume, delta
//! transfer, write strategy selection, and post-transfer metadata
//! finalization.
//!
//! # Submodules
//!
//! - `execute` - main transfer pipeline (`execute_transfer`)
//! - `finalize` - guard commit and metadata application
//! - `open` - source file opening with `O_NOATIME` support
//! - `special` - non-regular files copied as empty regular files
//! - `write_strategy` - write strategy selection (append, inplace, direct, temp-file)

mod execute;
mod finalize;
mod open;
mod special;
mod verify_redo;
mod write_strategy;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use open::take_fsync_call_count;
pub(super) use verify_redo::execute_transfer;

/// Whether a missing hard-link group member at `destination` has a basis to
/// stand on, so it is handled where it stands rather than parked for the
/// group's last member: a regular file in a basis directory, a
/// `--partial-dir` file, or a fuzzy basis. The caller has already found the
/// destination itself missing.
///
/// upstream: generator.c:2195-2207 (try_dests_reg() sets statret to 0),
/// :2214-2218 (a partial file jumps to prepare_to_open), :2222-2248 (a fuzzy
/// basis sets statret to 0) - all ahead of the park at :2253-2259.
pub(crate) fn hard_link_member_has_basis(
    context: &mut crate::local_copy::CopyContext,
    destination: &std::path::Path,
    relative: Option<&std::path::Path>,
    metadata: &std::fs::Metadata,
) -> bool {
    let in_basis_dir = relative.is_some_and(|relative| {
        context.reference_directories().iter().any(|reference| {
            let candidate = crate::local_copy::executor::resolve_reference_candidate(
                reference.path(),
                relative,
                destination,
            );
            std::fs::metadata(candidate).is_ok_and(|meta| meta.is_file())
        })
    });
    if in_basis_dir || write_strategy::one_inplace_partial_file(context, destination).is_some() {
        return true;
    }
    if context.fuzzy_level_enabled() == 0 || !metadata.is_file() {
        return false;
    }
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs() as i64);
    context.fuzzy_dirlist_has_basis(destination, metadata.len(), mtime)
}

/// Whether a single transfer pass completed or must be redone.
///
/// Mirrors upstream's `recv_ok` for the two outcomes the local executor can
/// produce: `recv_ok == 1` (committed) and `recv_ok == 0` (the whole-file
/// re-checksum failed, so the update is kept and the file is queued for the
/// phase-2 redo). upstream: receiver.c:1342-1381.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::local_copy) enum TransferOutcome {
    /// The pass committed; nothing further is owed for this file.
    Complete,
    /// An `--append-verify` pass appended its tail but the whole-file
    /// re-checksum disagreed. The appended bytes stay on disk and the caller
    /// must rerun the file as an ordinary delta transfer.
    /// upstream: receiver.c:1375 `send_msg_int(MSG_REDO, ndx)`.
    VerificationFailed,
    /// The source ended before the length this pass was sized from - it
    /// shrank mid-read - so the staged result carries a stale tail and was
    /// discarded instead of committed. The caller must rerun the file once
    /// against the source as it is now.
    ///
    /// upstream reaches the same redo through the checksum: a source read
    /// error makes the sender deliberately corrupt the whole-file checksum
    /// (match.c:454-463), the receiver fails verification, unlinks the temp
    /// file and queues the file for the phase-2 resend
    /// (receiver.c:1335,1342-1379 `send_msg_int(MSG_REDO, ndx)`), and the
    /// resend re-opens and re-fstats the shrunken file (sender.c:730-762).
    SourceChanged,
    /// A block the truncated strong sum matched was not the basis block, so
    /// the staged result was discarded instead of committed. The caller must
    /// rerun the file once with full-width sums.
    ///
    /// upstream: receiver.c:534 fails `recv_ok`, receiver.c:1335 unlinks the
    /// temp file and receiver.c:1372-1375 queues the phase-2 resend.
    ChecksumMismatch,
}

/// Boolean flags controlling file transfer behavior.
///
/// Groups the boolean parameters that govern write strategy, comparison mode,
/// and platform-specific preservation options for `execute_transfer`.
#[derive(Clone, Copy, Debug)]
pub(super) struct TransferFlags {
    /// Whether append mode is allowed for existing files.
    pub append_allowed: bool,
    /// Whether to verify appended data matches the source.
    pub append_verify: bool,
    /// Whether to always transfer the entire file (no delta).
    pub whole_file_enabled: bool,
    /// Whether to update the file in place (no temp file).
    pub inplace_enabled: bool,
    /// Whether to keep partial transfers on interruption.
    pub partial_enabled: bool,
    /// Whether to use sparse writes for zero-filled regions.
    pub use_sparse_writes: bool,
    /// Whether to compress data during transfer.
    pub compress_enabled: bool,
    /// Whether to compare files by size only.
    pub size_only_enabled: bool,
    /// Whether to ignore modification times when comparing.
    pub ignore_times_enabled: bool,
    /// Whether to use checksums for comparison.
    pub checksum_enabled: bool,
    /// Whether to preserve extended attributes.
    ///
    /// On Unix this is POSIX extended attributes; on Windows it maps `-X`
    /// onto NTFS Alternate Data Streams so the `CopyFileExW` fast path can
    /// decide whether to keep or strip the streams the kernel copied.
    #[cfg(all(any(unix, windows), feature = "xattr"))]
    pub preserve_xattrs: bool,
    /// Whether the destination's extended attributes differed from the
    /// source's before the copy touched them.
    ///
    /// Drives the itemize `x` column. upstream: `generator.c:608-613` sets
    /// `ITEM_REPORT_XATTR` from `xattr_diff()`, never from `preserve_xattrs`
    /// alone, so this is captured once in `copy_file` while the destination is
    /// still untouched and carried down to every record site.
    pub xattrs_changed: bool,
    /// Whether to preserve ACLs (Unix only).
    #[cfg(all(any(unix, windows), feature = "acl"))]
    pub preserve_acls: bool,
    /// Whether this pass is the phase-2 resend, which matches with full-width
    /// strong sums (upstream: generator.c:2694, receiver.c:955
    /// `csum_length = SUM_LENGTH`).
    pub redoing: bool,
}

impl TransferFlags {
    /// Returns whether xattrs preservation is effectively enabled,
    /// accounting for compile-time feature flags.
    ///
    /// The sole caller is `wincopy::reconcile_copied_ads`, itself
    /// `#[cfg(feature = "xattr")]` inside the `#[cfg(target_os = "windows")]`
    /// `wincopy` module: it decides whether to keep or strip the Alternate Data
    /// Streams `CopyFileExW` copied. The gate is that intersection exactly,
    /// because `-D warnings` makes an unused method fatal.
    ///
    /// The itemize `x` column is driven by `xattrs_changed` instead, because
    /// upstream reports it from a comparison rather than from the flag.
    #[cfg(all(target_os = "windows", feature = "xattr"))]
    #[inline]
    pub(super) const fn xattrs_enabled(self) -> bool {
        self.preserve_xattrs
    }

    /// Returns whether ACL preservation is effectively enabled,
    /// accounting for compile-time feature flags.
    #[inline]
    pub(super) const fn acls_enabled(self) -> bool {
        #[cfg(all(any(unix, windows), feature = "acl"))]
        {
            self.preserve_acls
        }
        #[cfg(not(all(any(unix, windows), feature = "acl")))]
        {
            false
        }
    }
}
