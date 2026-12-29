//! Upstream-format reporting for an entry `atomic_create()` could not create.
//!
//! A local copy runs upstream's generator code, so a failed `mknod`,
//! `symlink`, or hard `link` prints the same `rsyserr(FERROR_XFER, ...)` line
//! a network receiver does. The entry is skipped, the run goes on, and the
//! recorded `got_xfer_error` finishes it `RERR_PARTIAL` (23).
//!
//! # Upstream Reference
//!
//! - `generator.c:2697-2703` - `recv_generator: failed to stat %s`
//! - `generator.c:2972-2975` - `symlink %s -> "%s" failed`
//! - `generator.c:2998-2999` - `mknod %s failed`
//! - `hlink.c:500-501` - `link %s => %s failed`
//! - `log.c:606-607` - `FERROR_XFER` sets `got_xfer_error`

use std::io;
use std::path::Path;

pub(crate) use logging::full_fname;
use logging::slash_path;

use crate::local_copy::{CopyContext, LocalCopyError, LocalCopyErrorKind, upstream_io_error};

/// Reports a failed `mknod` of a FIFO, socket, or device node.
pub(crate) fn report_mknod_failure(
    context: &mut CopyContext,
    destination: &Path,
    error: &io::Error,
) {
    report(
        context,
        &format!("mknod {} failed", full_fname(destination)),
        error,
    );
}

/// Reports a regular file's destination that could not be examined for any
/// reason but its absence.
pub(crate) fn report_stat_failure(
    context: &mut CopyContext,
    destination: &Path,
    error: &io::Error,
) {
    report(
        context,
        &format!("recv_generator: failed to stat {}", full_fname(destination)),
        error,
    );
}

/// Reports a failed `symlink`; `target` is the link text that was written.
pub(crate) fn report_symlink_failure(
    context: &mut CopyContext,
    destination: &Path,
    target: &Path,
    error: &io::Error,
) {
    report(
        context,
        &format!(
            "symlink {} -> \"{}\" failed",
            full_fname(destination),
            target.display()
        ),
        error,
    );
}

/// Reports a failed hard `link` of `destination` to its group `leader`.
///
/// Upstream names the leader by its transfer-relative name, unquoted.
pub(crate) fn report_link_failure(
    context: &mut CopyContext,
    destination: &Path,
    leader: &Path,
    error: &io::Error,
) {
    let leader = leader
        .strip_prefix(context.destination_root())
        .unwrap_or(leader);
    report(
        context,
        &format!(
            "link {} => {} failed",
            full_fname(destination),
            slash_path(leader)
        ),
        error,
    );
}

/// `rsyserr(FERROR_XFER, ...)` from the generator: `who_am_i()` is always
/// `generator` for `atomic_create()` and for `recv_generator()` itself.
pub(crate) fn report(context: &mut CopyContext, what: &str, error: &io::Error) {
    report_as(context, "generator", what, error);
}

/// Reports a filter file of a source that could not be opened, in a run that
/// deletes.
///
/// upstream: exclude.c `parse_filter_file()` goes on without the rules. Here
/// the files that they may protect stay, and the run exits 23.
pub(crate) fn report_unread_source_filter(context: &mut CopyContext, error: &LocalCopyError) {
    if let LocalCopyErrorKind::Io {
        action,
        path,
        source,
    } = error.kind()
    {
        let what = format!("failed to {action} {}", full_fname(path));
        report_as(context, "sender", &what, source);
    }
}

fn report_as(context: &mut CopyContext, role: &str, what: &str, error: &io::Error) {
    logging::escape::eprint_terminal_fmt(format_args!(
        "rsync: [{role}] {what}: {}",
        upstream_io_error(error)
    ));
    context.record_create_error();
}
