//! The `--append-verify` append -> verify -> retain -> redo cycle.
//!
//! Upstream gets this for free on a local transfer because "local" is just a
//! client and a server exchanging the ordinary protocol over a socketpair
//! (main.c:1656 sets `local_server`, main.c:693 forks `local_child`, and
//! main.c:1073-1291 forks again so `recv_files()` and `generate_files()` run
//! concurrently). The local executor is a separate implementation of that
//! transfer, so it has to reproduce the semantics explicitly:
//!
//! 1. **Append first.** The sender jumps `last_match` to the destination's
//!    length and zeroes the block count (match.c:460-483), and the generator
//!    writes a sum header with no block sums (generator.c:2915), so pass one is
//!    always a pure append.
//! 2. **Verify the whole file.** `receive_data()` compares the sender's
//!    whole-file checksum with the receiver's (receiver.c:561-562). With
//!    `--append-verify` both sides fold the pre-existing prefix into that sum
//!    (match.c:469-483, receiver.c:556-570) and then the identical appended
//!    tail, so the comparison is exactly "do the two prefixes agree".
//! 3. **Retain the result.** `--append` implies `--inplace`
//!    (options.c:3031-3042), so `finish_transfer()` runs even for `recv_ok == 0`
//!    (receiver.c:1514-1519) and the appended bytes stay on disk.
//! 4. **Warn and request the redo** (receiver.c:1502-1543).
//! 5. **Redo as an ordinary delta.** The generator re-enters `recv_generator()`
//!    with `append_mode` negated and `ignore_times` bumped
//!    (generator.c:3145-3182), and `whole_file` was already forced to 0 for the
//!    whole session because append mode is active (generator.c:3298-3299), so
//!    the retained partial is described as the delta basis
//!    (generator.c:2906 -> generate_and_send_sums).

use std::fs;
use std::path::{Path, PathBuf};

use ::metadata::MetadataOptions;

use crate::local_copy::executor::AltDestBasis;
use crate::local_copy::{CopyContext, LocalCopyError, LocalCopyExecution};

use super::execute::execute_transfer_once;
use super::{TransferFlags, TransferOutcome};

/// Executes the data transfer for a single regular file, including the
/// `--append-verify` phase-2 redo when the first pass fails verification.
///
/// The common case is a single call to [`execute_transfer_once`]. Only an
/// `--append-verify` pass whose whole-file re-checksum disagreed runs a second
/// pass, and that pass is an ordinary delta transfer against the partial the
/// first pass left on disk.
#[allow(clippy::too_many_arguments)]
pub(in crate::local_copy) fn execute_transfer(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    metadata_options: MetadataOptions,
    record_path: &Path,
    existing_metadata: Option<&fast_io::EntryMetadata>,
    destination_previously_existed: bool,
    file_type: fs::FileType,
    relative: Option<&Path>,
    flags: TransferFlags,
    mode: LocalCopyExecution,
    copy_source_override: Option<crate::local_copy::executor::AltCopySource>,
    reference_basis: Option<PathBuf>,
    alt_dest_basis: Option<AltDestBasis>,
) -> Result<(), LocalCopyError> {
    let outcome = execute_transfer_once(
        context,
        source,
        destination,
        metadata,
        metadata_options.clone(),
        record_path,
        existing_metadata,
        destination_previously_existed,
        file_type,
        relative,
        flags,
        mode,
        copy_source_override.clone(),
        reference_basis.clone(),
        alt_dest_basis.clone(),
    )?;

    let redo_outcome = match outcome {
        TransferOutcome::Complete => return Ok(()),
        TransferOutcome::VerificationFailed => {
            warn_verification_failed(context, record_path);

            // The first pass appended in place, so the destination now holds
            // the full source length with a wrong prefix. Re-stat it: that
            // partial is the delta basis for the redo, exactly as upstream's
            // `generate_and_send_sums()` reads the retained file. Losing it
            // between the passes means there is nothing to re-delta, so a stat
            // failure is a hard error rather than a fall-back to a whole-file
            // copy.
            let retained =
                fast_io::destination_at::symlink_metadata(destination).map_err(|error| {
                    LocalCopyError::io("inspect retained partial", destination.to_path_buf(), error)
                })?;

            execute_transfer_once(
                context,
                source,
                destination,
                metadata,
                metadata_options,
                record_path,
                Some(&retained),
                // The destination existed before this pass: upstream counts
                // `stats.created_files++` only on the non-redo leg
                // (receiver.c:1035-1044 recv_files()).
                true,
                file_type,
                relative,
                redo_flags(flags, context.sparse_enabled()),
                mode,
                copy_source_override,
                reference_basis,
                // The retained partial is the basis now, not the alt file.
                None,
            )?
        }
        TransferOutcome::SourceChanged | TransferOutcome::ChecksumMismatch => {
            // The staged result was discarded: either the source shrank while
            // the first pass was reading it, so it carried a stale tail, or a
            // block the short strong sum matched was not the basis block. Warn
            // the way upstream's receiver does when the whole-file checksum
            // fails (receiver.c:1502-1533), then rerun the file once with
            // full-width sums. The retry re-opens the source and sizes itself
            // from a fresh `fstat`, exactly as upstream's phase-2 resend does
            // (sender.c:790-859), so it lands bytes consistent with the file
            // as it is now. `metadata` is deliberately NOT refreshed: upstream
            // stamps the redone destination with the attributes the file list
            // recorded (`set_file_attrs` reads the flist entry), not with a
            // re-stat.
            let retained = update_retained(outcome, &flags);
            report_verification_failure(context, record_path, &flags, false, retained);

            execute_transfer_once(
                context,
                source,
                destination,
                metadata,
                metadata_options,
                record_path,
                existing_metadata,
                destination_previously_existed,
                file_type,
                relative,
                source_changed_redo_flags(flags),
                mode,
                copy_source_override,
                reference_basis,
                alt_dest_basis,
            )?
        }
    };

    // Upstream bounds the redo to ONE retry: the resend arrives with
    // `FLAG_FILE_SENT` already set, so the receiver runs it with `redoing = 1`
    // (receiver.c:1023-1032) and a second failure logs `FERROR_XFER` with no
    // further `MSG_REDO` (receiver.c:1512,1534-1537 - the request is guarded
    // by `if (!redoing)`). Mirror that: report the discarded update and stop.
    // The exit-23 flags from `note_short_source_read` are already recorded.
    if redo_outcome != TransferOutcome::Complete {
        let retained = update_retained(redo_outcome, &flags);
        report_verification_failure(context, record_path, &flags, true, retained);
    }

    Ok(())
}

/// The flag set for the shrink redo pass.
///
/// upstream: generator.c:3137-3181 - the redo dispatch in
/// `check_for_finished_files` negates `append_mode` and bumps `ignore_times`
/// around `recv_generator()`, so the resend can never resume-append and can
/// never be quick-check skipped (the discarded pass may have left a
/// destination whose size and mtime already look current). `whole_file` is NOT
/// touched: it stays whatever the session selected.
fn source_changed_redo_flags(flags: TransferFlags) -> TransferFlags {
    TransferFlags {
        append_allowed: false,
        append_verify: false,
        ignore_times_enabled: true,
        redoing: true,
        ..flags
    }
}

/// Whether a failed pass left its update under the destination's name.
///
/// upstream: receiver.c:1515 - `!inplace` is part of the "discarded" test.
fn update_retained(outcome: TransferOutcome, flags: &TransferFlags) -> bool {
    match outcome {
        TransferOutcome::VerificationFailed => true,
        TransferOutcome::SourceChanged => flags.inplace_enabled,
        TransferOutcome::ChecksumMismatch | TransferOutcome::Complete => false,
    }
}

/// Prints upstream's verification-failure line for a failed local pass.
///
/// `redoing` selects the phase-2 `ERROR` form over the first-pass `WARNING`.
/// `in_place` says the failed update is still where it was written. A
/// discarded pass has no surviving `partialptr` by the time upstream reports
/// it - receiver.c:1478-1493 nulls it once `finish_transfer()` saves the temp
/// as the partial file, and a plain temp is simply unlinked - so it always
/// reads "discarded", partial modes included.
///
/// upstream: receiver.c:1512-1533, via the shared `logging::verification_failure`.
fn report_verification_failure(
    context: &CopyContext,
    record_path: &Path,
    flags: &TransferFlags,
    redoing: bool,
    in_place: bool,
) {
    let state = logging::VerifyFailure {
        redoing,
        read_batch: false,
        stdout_format_has_i: context.options().is_itemize_active(),
        keep_partial: flags.partial_enabled,
        has_partial_path: false,
        partial_dir: context.options().partial_directory_path().is_some(),
        inplace: in_place,
    };
    if let Some((_, line)) = logging::verification_failure(record_path, state) {
        logging::escape::eprint_terminal_line(&line);
    }
}

/// The flag set upstream's generator installs around the phase-2 redo.
///
/// upstream: generator.c:3145-3150 negates `append_mode` and bumps
/// `ignore_times`; generator.c:3298-3299 already forced `whole_file = 0` for the
/// session because append mode is active, which is what overrides the
/// `whole_file = 1` default a local transfer would otherwise carry
/// (main.c:688); receiver.c:1027-1028,1037-1038 negates `sparse_files` alongside
/// `append_mode`, restoring whatever `--sparse` asked for.
fn redo_flags(flags: TransferFlags, sparse_enabled: bool) -> TransferFlags {
    TransferFlags {
        append_allowed: false,
        append_verify: false,
        whole_file_enabled: false,
        // Without this the quick-check would skip the redo outright: the
        // retained partial now has the source's size, and pass one already
        // stamped it with the source's mtime.
        ignore_times_enabled: true,
        use_sparse_writes: sparse_enabled,
        redoing: true,
        ..flags
    }
}

/// Emits upstream's retained-update warning for a failed verification.
///
/// upstream: receiver.c:1512-1533. The line is gated behind
/// `INFO_GTE(NAME, 1) || stdout_format_has_i` (receiver.c:1513) and carries the
/// transfer-relative name, never an absolute path.
///
/// `keptstr` is unconditionally `"retained"`. Upstream reaches that string
/// because `--append` implies `--inplace` (options.c:3031-3042), which takes
/// receiver.c:1227-1231 past both the `"discarded"` and the
/// `"put into partial-dir"` leg. The local executor arrives at the same place by
/// a different route: this warning is reachable only when `append_offset > 0`,
/// which pins `select_write_strategy` to `WriteStrategy::Append`, and that
/// strategy writes straight into the destination - so the update is retained
/// there no matter what `--partial-dir` says.
///
/// `redostr` is `" (will try again)"` because the local executor never replays a
/// batch, and the code is `FWARNING` rather than `FERROR_XFER` because the redo
/// this warning announces has not run yet (upstream's `redoing` is still 0).
///
/// The line goes to stderr because upstream emits it as `FWARNING`
/// (rsync.h:289, routed by log.c:606-608), matching the other stderr notices
/// this executor writes.
fn warn_verification_failed(context: &CopyContext, record_path: &Path) {
    if !logging::info_gte(logging::InfoFlag::Name, 1) && !context.options().is_itemize_active() {
        return;
    }
    logging::escape::eprint_terminal_fmt(format_args!(
        "WARNING: {} failed verification -- update retained (will try again).",
        record_path.display()
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags() -> TransferFlags {
        TransferFlags {
            append_allowed: true,
            append_verify: true,
            whole_file_enabled: true,
            inplace_enabled: false,
            partial_enabled: false,
            use_sparse_writes: false,
            compress_enabled: false,
            size_only_enabled: false,
            ignore_times_enabled: false,
            checksum_enabled: false,
            #[cfg(all(any(unix, windows), feature = "xattr"))]
            preserve_xattrs: false,
            xattrs_changed: false,
            #[cfg(all(any(unix, windows), feature = "acl"))]
            preserve_acls: false,
            redoing: false,
        }
    }

    #[test]
    fn redo_negates_append_and_forces_a_delta_pass() {
        // Each of these is load-bearing for the redo to reproduce upstream's
        // second pass: still appending would re-append nothing, whole-file
        // would re-send the file as pure literal instead of re-deltaing the
        // retained partial, and honouring times would skip the file entirely
        // because pass one already gave it the source's size and mtime.
        let redo = redo_flags(flags(), false);
        assert!(!redo.append_allowed);
        assert!(!redo.append_verify);
        assert!(!redo.whole_file_enabled);
        assert!(redo.ignore_times_enabled);
    }

    #[test]
    fn redo_restores_sparse_writes_from_the_session_setting() {
        // upstream: receiver.c:1027-1028,1037-1038 negates sparse_files alongside
        // append_mode, so --sparse suppressed during the append comes back for
        // the redo. Without --sparse it must stay off.
        assert!(redo_flags(flags(), true).use_sparse_writes);
        assert!(!redo_flags(flags(), false).use_sparse_writes);
    }

    /// A source that gets shorter under `--inplace` leaves the new data in the
    /// destination, and the line must not say that it was discarded.
    #[test]
    fn an_in_place_update_of_a_shorter_source_is_retained() {
        let mut in_place = flags();
        in_place.inplace_enabled = true;
        assert!(update_retained(TransferOutcome::SourceChanged, &in_place));
        assert!(!update_retained(TransferOutcome::SourceChanged, &flags()));
        assert!(update_retained(
            TransferOutcome::VerificationFailed,
            &flags()
        ));
    }

    #[test]
    fn redo_preserves_unrelated_flags() {
        // The redo negates only what upstream negates; everything else is the
        // session's setting and must survive.
        let mut base = flags();
        base.compress_enabled = true;
        base.checksum_enabled = true;
        base.inplace_enabled = true;
        let redo = redo_flags(base, false);
        assert!(redo.compress_enabled);
        assert!(redo.checksum_enabled);
        assert!(redo.inplace_enabled);
    }
}
