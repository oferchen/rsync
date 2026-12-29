//! Result mapping: server statistics to client summary and SSH child
//! exit-status to rsync exit codes.
//!
//! These helpers translate the outcome of an SSH transfer (the server stats and
//! the remote child's exit status) into the client-facing summary and error
//! surfaces, mirroring upstream `main.c:wait_process_with_flush()` and
//! `log.c:log_exit()`. The remote child inherits our stderr, so its output is
//! never formatted here.

use std::time::Duration;

use rsync_io::ssh::{CleanupChild, SshChildHandle};

use super::super::super::summary::{
    ClientEntryMetadata, ClientEvent, ClientSummary, ListOnlyEntryFields,
};
use crate::exit_code::{ExitCode, finished_run_exit, io_error_exit_code};
use crate::server::ServerStats;

/// The code this side of a finished transfer owes for its own errors.
pub(super) fn own_exit_code(stats: &ServerStats) -> Option<i32> {
    let (io_error, got_xfer_error) = match stats {
        ServerStats::Receiver(s) => (s.io_error, s.got_xfer_error),
        ServerStats::Generator(s) => (s.io_error, s.got_xfer_error),
    };
    io_error_exit_code(io_error, got_xfer_error)
}

/// Converts server-side statistics to a client summary.
///
/// Maps the statistics returned by the server (receiver or generator) into the
/// format expected by the client summary. Uses the available server statistics
/// (files listed, files transferred, and bytes sent/received) to create a
/// LocalCopySummary with the most relevant fields populated. The elapsed time
/// is used to calculate the transfer rate (bytes/sec) shown in the summary output.
pub(in crate::client::remote) fn convert_server_stats_to_summary(
    stats: ServerStats,
    elapsed: Duration,
) -> ClientSummary {
    use engine::local_copy::LocalCopySummary;

    // The io_error->RERR_* rule (cleanup.c:229-237, incl. the `|| got_xfer_error`
    // lift to RERR_PARTIAL) has one owner in the exit funnel; both the daemon
    // and SSH stat converters route through it so the rule cannot drift.
    let own_exit = own_exit_code(&stats);

    // upstream: generator.c:2020 - in list-only mode the receiver captures every
    // flist entry's metadata instead of requesting file data; convert those into
    // metadata-bearing events so the client can render the listing. The daemon
    // transport does the same in `daemon_transfer/orchestration/stats.rs`;
    // without this drain an SSH `--list-only` pull completes silently.
    let list_only_events: Vec<ClientEvent> = match stats {
        ServerStats::Receiver(ref transfer_stats) => transfer_stats
            .list_only_entries
            .iter()
            .map(|entry| {
                let metadata = ClientEntryMetadata::from_list_only_entry(&ListOnlyEntryFields {
                    mode: entry.mode,
                    size: entry.size,
                    mtime: entry.mtime,
                    mtime_nsec: entry.mtime_nsec,
                    atime: entry.atime,
                    atime_nsec: entry.atime_nsec,
                    crtime: entry.crtime,
                    crtime_nsec: entry.crtime_nsec,
                    symlink_target: entry.symlink_target.clone(),
                    is_symlink: entry.is_symlink,
                });
                ClientEvent::from_list_only_entry(entry.path.clone(), metadata)
            })
            .collect(),
        ServerStats::Generator(_) => Vec::new(),
    };

    let local_summary = match stats {
        ServerStats::Receiver(ref transfer_stats) => {
            // SSH-pull: local side ran the receiver and its `--delete` sweep.
            let s = LocalCopySummary::from_receiver_stats(
                transfer_stats.files_listed,
                transfer_stats.files_transferred,
                transfer_stats.transferred_file_size,
                transfer_stats.bytes_received,
                transfer_stats.bytes_sent,
                transfer_stats.total_source_bytes,
                elapsed,
                transfer_stats.literal_data,
                transfer_stats.matched_data,
                transfer_stats.flist_size,
                transfer_stats.delete_stats,
                transfer_stats.created_stats,
                engine::local_copy::FileTypeTotals {
                    dirs: transfer_stats.num_dirs,
                    symlinks: transfer_stats.num_symlinks,
                    devices: transfer_stats.num_devices,
                    specials: transfer_stats.num_specials,
                },
            );
            let s = s.with_file_list_times(
                transfer_stats.flist_buildtime_ms,
                transfer_stats.flist_xfertime_ms,
            );
            // upstream: main.c:468-470 prints stats.touched_blocks_4k at protocol 33+.
            s.with_touched_blocks_4k(transfer_stats.touched_blocks_4k)
        }
        ServerStats::Generator(ref generator_stats) => {
            // SSH-push: local side ran the sender/generator; the remote
            // receiver reported its delete counters via `NDX_DEL_STATS`.
            let s = LocalCopySummary::from_generator_stats(
                generator_stats.files_listed,
                generator_stats.files_transferred,
                generator_stats.transferred_file_size,
                generator_stats.bytes_read,
                generator_stats.bytes_sent,
                generator_stats.total_size,
                elapsed,
                generator_stats.literal_data,
                generator_stats.matched_data,
                generator_stats.delete_stats,
                generator_stats.created_stats,
                engine::local_copy::FileTypeTotals {
                    dirs: generator_stats.num_dirs,
                    symlinks: generator_stats.num_symlinks,
                    devices: generator_stats.num_devices,
                    specials: generator_stats.num_specials,
                },
            );
            let s = s.with_file_list_times(
                generator_stats.flist_buildtime_ms,
                generator_stats.flist_xfertime_ms,
            );
            // upstream: main.c:468-470 prints stats.touched_blocks_4k at protocol 33+.
            s.with_touched_blocks_4k(generator_stats.touched_blocks_4k)
        }
    };

    let mut summary = ClientSummary::from_summary(local_summary);
    if !list_only_events.is_empty() {
        summary = summary.with_events(list_only_events);
    }

    if let Some(exit_code) = own_exit {
        summary.set_io_error_exit_code(exit_code);
    }

    summary
}

/// Maps an SSH child process exit status to an rsync exit code.
///
/// Mirrors upstream rsync's `wait_process_with_flush()` in `main.c:220`:
/// - Normal exit: `WEXITSTATUS(status)` is propagated raw. Known RERR_*
///   codes keep their named variant; any other status (for example a remote
///   rsync exit 42 or an SSH connection failure exit 255) round-trips
///   verbatim via [`ExitCode::Other`].
/// - Killed by signal with a core dump: `RERR_CRASHED` (15).
/// - Killed by signal without a core dump: `RERR_TERMINATED` (16).
/// - `waitpid()` failure / did not exit normally: `RERR_WAITCHILD` (21).
///
/// The resulting raw i32 flows unchanged into the worst-wins comparison
/// (cleanup.c:169-170) and ultimately to `process::exit`.
///
/// upstream: main.c:220 `wait_process_with_flush()`; cleanup.c:169-170.
pub(in crate::client::remote) fn map_child_exit_status(
    status: std::process::ExitStatus,
) -> ExitCode {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal().is_some() {
            return map_remote_end(RemoteEnd::Signaled {
                core_dumped: status.core_dumped(),
            });
        }
    }

    match status.code() {
        Some(code) => map_remote_end(RemoteEnd::Exited(code)),
        None => map_remote_end(RemoteEnd::Unknown),
    }
}

/// Reaps a remote shell after a finished transfer and returns its status when
/// that status decides the client's exit.
///
/// `own` is the code this side owes for its own errors; [`finished_run_exit`]
/// weighs the two. A `waitpid()` failure is `RERR_WAITCHILD`.
///
/// upstream: main.c client_run() and wait_process_with_flush()
pub(in crate::client::remote) fn finished_remote_shell_exit(
    wait: std::io::Result<std::process::ExitStatus>,
    own: Option<i32>,
) -> Option<ExitCode> {
    let remote = wait.map_or(ExitCode::WaitChild, map_child_exit_status);
    finished_run_exit(remote, own)
}

/// Maps an SSH child exit status the way an aborting client folds it in.
///
/// A client that fails exits through `_exit_cleanup()`, which takes
/// `WEXITSTATUS(status)` raw. For a child killed by a signal that is 0, so the
/// signal never outranks the local failure code; only the clean-finish reap
/// ([`map_child_exit_status`]) turns a signal into `RERR_TERMINATED` or
/// `RERR_CRASHED`. A remote shell that dies from a signal before the handshake
/// therefore leaves the client's `RERR_STREAMIO` (12) standing.
///
/// upstream: cleanup.c:165-170 `_exit_cleanup()`.
pub(in crate::client::remote) fn map_cleanup_child_exit_status(
    status: std::process::ExitStatus,
) -> ExitCode {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal().is_some() {
            return ExitCode::Ok;
        }
    }
    map_child_exit_status(status)
}

/// Polls the remote-shell child the way an aborting client does.
///
/// upstream: cleanup.c:165-171 `_exit_cleanup()` folds in the child's status
/// only when `wait_process(..., WNOHANG)` finds it already gone. A child still
/// running, or one `waitpid()` cannot report, leaves the local code standing
/// and is not waited for.
pub(in crate::client::remote) fn poll_cleanup_child(child: SshChildHandle) -> Option<ExitCode> {
    poll_cleanup_child_deferred(child).0
}

/// Non-blocking `WNOHANG` poll that defers `SIGUSR1` until the returned
/// [`CleanupChild`] guard is dropped.
pub(in crate::client::remote) fn poll_cleanup_child_deferred(
    child: SshChildHandle,
) -> (Option<ExitCode>, Option<CleanupChild>) {
    match child.poll_exit_deferred() {
        Ok((status, guard)) => (status.map(map_cleanup_child_exit_status), guard),
        Err(_) => (None, None),
    }
}

/// Maps the embedded SSH transport's remote exit report to an rsync exit code.
///
/// The embedded transport has no child to `waitpid()`; the server's
/// `exit-status` / `exit-signal` channel request carries the same facts, so it
/// maps exactly like [`map_child_exit_status`]. A status that does not fit an
/// `i32` cannot come from `WEXITSTATUS` and maps to `RERR_WAITCHILD`.
#[cfg(feature = "embedded-ssh")]
pub(in crate::client::remote) fn map_remote_exit(
    exit: rsync_io::ssh::embedded::RemoteExit,
) -> ExitCode {
    use rsync_io::ssh::embedded::RemoteExit;
    map_remote_end(match exit {
        RemoteExit::Status(code) => {
            i32::try_from(code).map_or(RemoteEnd::Unknown, RemoteEnd::Exited)
        }
        RemoteExit::Signal { core_dumped } => RemoteEnd::Signaled { core_dumped },
    })
}

/// How the remote side of an SSH transfer ended, independent of transport.
enum RemoteEnd {
    /// Exited normally with this status.
    Exited(i32),
    /// Killed by a signal.
    #[cfg(any(unix, feature = "embedded-ssh"))]
    Signaled { core_dumped: bool },
    /// The status could not be determined.
    Unknown,
}

/// Applies upstream's child-status mapping to a [`RemoteEnd`].
///
/// upstream: main.c:220-248 `wait_process_with_flush()`.
fn map_remote_end(end: RemoteEnd) -> ExitCode {
    match end {
        // upstream: main.c:248 - WEXITSTATUS is returned raw, never collapsed.
        RemoteEnd::Exited(0) => ExitCode::Ok,
        RemoteEnd::Exited(code) => ExitCode::from_raw(code),
        // upstream: main.c:237-246 - a child that did not exit normally maps to
        // RERR_CRASHED (core dump) or RERR_TERMINATED (killed by signal).
        #[cfg(any(unix, feature = "embedded-ssh"))]
        RemoteEnd::Signaled { core_dumped: true } => ExitCode::Crashed,
        #[cfg(any(unix, feature = "embedded-ssh"))]
        RemoteEnd::Signaled { core_dumped: false } => ExitCode::Terminated,
        // upstream: main.c:234-236/246 - a failed waitpid() maps to RERR_WAITCHILD.
        RemoteEnd::Unknown => ExitCode::WaitChild,
    }
}

#[cfg(all(test, windows))]
mod windows_exit_status_tests {
    use super::map_child_exit_status;
    use crate::exit_code::ExitCode;
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;

    // #202: On Windows the `#[cfg(unix)]` signal branch of `map_child_exit_status`
    // is compiled out, so every non-success child status is classified purely by
    // its exit code. These pins assert the upstream `main.c:248` contract that
    // `WEXITSTATUS` is propagated raw into the worst-wins comparison
    // (cleanup.c:169-170), driving the mapper directly (no live SSH needed).

    #[test]
    fn windows_exit_zero_maps_to_ok() {
        assert_eq!(map_child_exit_status(ExitStatus::from_raw(0)), ExitCode::Ok);
    }

    #[test]
    fn windows_command_not_found_127_maps_to_named_variant() {
        // An SSH "command not found" child exit (127) IS a known RERR_ code
        // (upstream errcode.h:64 RERR_CMD_NOTFOUND = 127), so it maps to the
        // named `ExitCode::CommandNotFound` - not `Other(127)`. Its numeric value
        // is still preserved (CommandNotFound -> 127), so it round-trips verbatim
        // into the worst-wins comparison; only the representation is named.
        let mapped = map_child_exit_status(ExitStatus::from_raw(127));
        assert_eq!(mapped, ExitCode::CommandNotFound);
        assert_eq!(mapped.as_i32(), 127);
    }

    #[test]
    fn windows_connection_failure_255_round_trips_verbatim() {
        // An SSH connection failure (255) likewise round-trips verbatim.
        assert_eq!(
            map_child_exit_status(ExitStatus::from_raw(255)),
            ExitCode::Other(255)
        );
    }

    #[test]
    fn windows_known_rerr_code_keeps_its_named_variant() {
        // A known RERR_* code (12 = `RERR_STREAMIO`) maps to its named variant,
        // not `ExitCode::Other`, but its numeric value is preserved so the
        // worst-wins comparison still sees 12.
        let mapped = map_child_exit_status(ExitStatus::from_raw(12));
        assert_eq!(mapped, ExitCode::from_raw(12));
        assert_eq!(mapped.as_i32(), 12);
        assert!(
            !matches!(mapped, ExitCode::Other(_)),
            "a known RERR_* code must keep its named variant, not fall to Other"
        );
    }
}

#[cfg(test)]
mod list_only_conversion_tests {
    use super::convert_server_stats_to_summary;
    use crate::server::ServerStats;
    use std::path::PathBuf;
    use std::time::Duration;
    use transfer::{ListOnlyEntry, TransferStats};

    fn entry(path: &str) -> ListOnlyEntry {
        ListOnlyEntry {
            path: PathBuf::from(path),
            mode: 0o100_644,
            size: 6,
            mtime: 1_700_000_000,
            mtime_nsec: 0,
            atime: 0,
            atime_nsec: 0,
            crtime: 0,
            crtime_nsec: 0,
            symlink_target: None,
            is_symlink: false,
        }
    }

    fn receiver_stats(entries: Vec<ListOnlyEntry>) -> ServerStats {
        ServerStats::Receiver(TransferStats {
            files_listed: entries.len(),
            list_only_entries: entries,
            ..TransferStats::default()
        })
    }

    /// An SSH `--list-only` pull carries its listing in the receiver's
    /// `list_only_entries`, never as transferred data. The converter is the only
    /// place those entries can become client-visible events, so a summary built
    /// without the drain completes silently with exit 0 - the failure mode this
    /// pins. The daemon transport reaches the same result through
    /// `daemon_transfer/orchestration/stats.rs`.
    ///
    /// upstream: generator.c:1633 `list_file_entry()`.
    #[test]
    fn receiver_list_only_entries_become_client_events() {
        let summary =
            convert_server_stats_to_summary(receiver_stats(vec![entry("f.txt")]), Duration::ZERO);

        let paths: Vec<_> = summary
            .events()
            .iter()
            .map(|event| event.relative_path().to_path_buf())
            .collect();
        assert_eq!(paths, vec![PathBuf::from("f.txt")]);
    }

    /// NON-VACUITY: an ordinary transfer captures no list-only entries, so the
    /// drain must add nothing. Without this the first test would also pass if
    /// the converter fabricated an event from any receiver stats.
    #[test]
    fn a_transfer_without_list_only_entries_produces_no_events() {
        let summary = convert_server_stats_to_summary(receiver_stats(Vec::new()), Duration::ZERO);
        assert!(
            summary.events().is_empty(),
            "a non-list-only receive must not synthesize events"
        );
    }

    /// 432 dedup pin (SSH leg). A `got_xfer_error` with no io_error bit lifts a
    /// clean SSH transfer to RERR_PARTIAL through the shared funnel rule. If this
    /// converter's `|| got_xfer_error` arm is dropped or diverges from the daemon
    /// leg's, this turns RED - the two legs can no longer disagree silently.
    ///
    /// upstream: cleanup.c:236-237.
    #[test]
    fn got_xfer_error_lifts_a_clean_run_to_partial() {
        let stats = ServerStats::Receiver(TransferStats {
            got_xfer_error: true,
            ..TransferStats::default()
        });
        let summary = convert_server_stats_to_summary(stats, Duration::ZERO);
        assert_eq!(summary.io_error_exit_code(), Some(23));
    }
}
