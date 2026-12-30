#![deny(unsafe_code)]

use std::fs::File;
use std::io::{self, Write};

use core::{
    client::{
        ClientConfig, ClientProgressObserver, ClientSummary, HumanReadableMode,
        StrongChecksumAlgorithm, run_client_with_observer,
    },
    message::{Message, Role},
};
use logging::{DebugFlag, InfoFlag, LogCode, debug_gte, drain_stamped_events_for_client, info_gte};
use logging_sink::{MessageSink, logfile::LogFileWriter};

use crate::frontend::escape::EscapeStyle;

use crate::frontend::{
    out_format::{OutFormat, OutFormatContext, emit_out_format},
    progress::{
        DeltaTransmissionState, DeltaTransmissionSummary, FlistBanner, LiveListing, LiveProgress,
        LiveRendered, LocalSessionOutput, NameOutputLevel, PendingDiagnostics, ProgressMode,
        ProgressOutputConfig, StderrMode, emit_list_only, emit_transfer_summary,
        partition_by_summary_stream, render_diagnostic_events,
    },
};

use super::messages::emit_message_with_fallback;
use super::with_output_writer;

/// Configuration for writing transfer output to a log file.
///
/// The handle is wrapped in a [`LogFileWriter`] so every line the renderers
/// produce is stamped with upstream's `"%Y/%m/%d %H:%M:%S [pid] "` prefix
/// (upstream: log.c:179-204 `logit()`).
pub(crate) struct LogFileConfig {
    pub(crate) file: LogFileWriter<File>,
    pub(crate) format: OutFormat,
}

/// Inputs for driving a client transfer and rendering its output.
pub(crate) struct TransferExecutionInputs<'a> {
    pub(crate) config: ClientConfig,
    pub(crate) msgs_to_stderr: bool,
    pub(crate) stderr_mode: StderrMode,
    pub(crate) progress_mode: Option<ProgressMode>,
    pub(crate) progress_output_config: ProgressOutputConfig,
    pub(crate) human_readable_mode: HumanReadableMode,
    pub(crate) itemize_changes: bool,
    /// `-ii` (the `-i` flag repeated) - upstream `stdout_format_has_i > 1`.
    pub(crate) itemize_repeated: bool,
    pub(crate) stats_level: u8,
    pub(crate) verbosity: u8,
    pub(crate) list_only: bool,
    pub(crate) dry_run: bool,
    /// `--only-write-batch` (upstream `write_batch < 0`): appends the
    /// `" (BATCH ONLY)"` speedup suffix in the summary trailer.
    pub(crate) only_write_batch: bool,
    /// `--info=copy`: opt-in to the oc-rsync `Copy method` line that reports
    /// which local-copy I/O acceleration (clonefile/reflink/io_uring) ran.
    pub(crate) show_copy_method: bool,
    /// `-U`/`--atimes`: render the ATIME column in `--list-only` output
    /// (upstream: generator.c list_file_entry() atimes_ndx field).
    pub(crate) show_atimes: bool,
    /// `--crtimes`: render the CRTIME column in `--list-only` output
    /// (upstream: generator.c list_file_entry() crtimes_ndx field).
    pub(crate) show_crtimes: bool,
    pub(crate) out_format_template: Option<&'a crate::frontend::out_format::OutFormat>,
    pub(crate) name_level: NameOutputLevel,
    pub(crate) name_overridden: bool,
    /// `--8-bit-output` / `-8`: pass high-bit characters through without
    /// octal escaping. When false (the default), non-printable bytes in
    /// filenames are escaped as `\#ooo` matching upstream log.c:filtered_fwrite.
    pub(crate) eight_bit_output: bool,
    pub(crate) log_file: Option<LogFileConfig>,
}

/// Drives the client transfer and final summaries.
pub(crate) fn execute_transfer<Out, Err>(
    stdout: &mut Out,
    stderr: &mut MessageSink<Err>,
    inputs: TransferExecutionInputs<'_>,
) -> i32
where
    Out: Write,
    Err: Write,
{
    let TransferExecutionInputs {
        config,
        msgs_to_stderr,
        stderr_mode,
        progress_mode: requested_progress_mode,
        progress_output_config,
        human_readable_mode,
        itemize_changes,
        itemize_repeated,
        stats_level,
        verbosity,
        list_only,
        dry_run,
        only_write_batch,
        show_copy_method,
        show_atimes,
        show_crtimes,
        out_format_template,
        name_level,
        name_overridden,
        eight_bit_output,
        log_file,
    } = inputs;
    let has_log_file = log_file.is_some();

    // `StderrMode::All` is handled by the caller setting `msgs_to_stderr = true`.
    // `Client` mode applies to remote transfers only (server-side message routing);
    // for local transfers it behaves identically to `Errors`.
    let _ = stderr_mode;

    // Capture the sender role before `config` is consumed by the client driver.
    // Threaded into `OutFormatContext` so the itemize renderer picks the correct
    // direction arrow (upstream: log.c:1019-1022 - `<` for sender, `>` otherwise).
    let is_sender = config.is_local_sender();
    // upstream: log.c `%o` reports `recv` on the receiving client (a pull) and
    // `send` otherwise (a push or a local copy) - a different split than the
    // itemize arrow, so it needs its own signal rather than `is_sender`.
    let is_pull = config.is_pull();
    // upstream: log.c %U/%G render the numeric id only under -o/-g (uid_ndx/
    // gid_ndx); otherwise 0 / "DEFAULT".
    let preserve_owner = config.preserve_owner();
    let preserve_group = config.preserve_group();
    // upstream: flist.c:2849-2852 picks exactly one banner in send_file_list():
    // `show_filelist_progress` (flist.c:176: `INFO_GTE(FLIST, 1) && xfer_dirs
    // && !am_server && !inc_recurse`) prints `building file list ... done`,
    // otherwise `inc_recurse && INFO_GTE(FLIST, 1) && !am_server` prints
    // `sending incremental file list`.
    // - `!am_server` means the sender prints it: the client is the sender on a
    //   push and a local copy, and the receiver on a pull (which prints its own
    //   `receiving ...` banner), so a pull prints neither here.
    // - `inc_recurse` is the negotiated CF_INC_RECURSE bit (compat.c:782). A
    //   local copy's server half is the receiver, which grants it only at
    //   protocol >= 30 (compat.c:738-748) and when set_allow_inc_recurse()
    //   leaves `allow_inc_recurse` set (compat.c:177-184): recursion without
    //   --qsort or --no-inc-recursive, and none of the receiver-side
    //   --delete-before, --delete-after, --delay-updates or --prune-empty-dirs.
    // - `xfer_dirs` is `recurse || dirs || list_only` (options.c:2777-2780).
    //
    // A remote push prints its banner live at file-list-send time instead
    // (generator/transfer/orchestrator.rs), ahead of the per-file rows that
    // stream straight to stdout; only a local copy takes the banner from here,
    // via the post-hoc renderer or, under `--progress`, the live session header.
    //
    // upstream: flist.c:181 - `start_filelist_progress()` returns early under
    // `quiet`, which `info_gte` does not model, so it needs its own term. The
    // incremental banner is an FCLIENT line, which rwrite() turns into FINFO
    // and drops under `quiet` (log.c:586, log.c:614). Neither banner has a
    // verbosity gate: `-P` raises FLIST to 2 without `-v` (options.c:2985).
    let inc_recurse = config.local_inc_recurse();
    // A pure-local copy (no remote operand): `is_local_sender()` reports false
    // for the local `local_server` case and `is_pull()` is false. Only the
    // in-process engine has its generator/sender diagnostics rendered post-hoc;
    // a local copy over a `--server` child prints them live, as a push does.
    let in_process_local =
        !config.is_pull() && !is_sender && !core::client::local_copy_uses_server_child(&config);
    let flist_banner = if !info_gte(InfoFlag::Flist, 1) || config.quiet() || !in_process_local {
        FlistBanner::None
    } else if inc_recurse {
        FlistBanner::Incremental
    } else if config.recursive() || config.dirs() || config.list_only() {
        FlistBanner::Building
    } else {
        FlistBanner::None
    };
    // upstream: main.c:688-691 forces whole_file=1 for a local transfer unless
    // the user passed --[no-]whole-file; the local-copy default is therefore
    // whole-file. This decides the `delta-transmission` wording.
    let whole_file = config.whole_file();
    // upstream: generator.c:3299-3304 + match.c:539-542 - the delta-transmission
    // notice fires at DEBUG_GTE(FLIST, 1) and the match_report `total:` line at
    // DEBUG_GTE(DELTASUM, 1); both first activate at -vv and honour --debug
    // overrides. Only wire them for the local-copy path; network
    // transfers emit them live from the generator/sender.
    let delta_state = if whole_file {
        DeltaTransmissionState::Disabled
    } else {
        DeltaTransmissionState::Enabled
    };
    let delta_notice = DeltaTransmissionSummary {
        notice: (in_process_local && debug_gte(DebugFlag::Flist, 1)).then_some(delta_state),
        // upstream: match_report() (match.c:539-542) is gated on DEBUG_GTE(DELTASUM, 1)
        // alone - `--whole-file` does not suppress it, it just leaves the match
        // counters at zero. MEASURED against rsync 3.4.4: both `-rvv` and
        // `-rvv --no-whole-file` print the line.
        emit_total: in_process_local && debug_gte(DebugFlag::Deltasum, 1),
    };
    // Capture the preserve-links state before `config` is consumed so the
    // `--list-only` renderer knows whether to append the ` -> <target>` arrow
    // to symlink rows (upstream: generator.c:1661-1662 gates it on preserve_links).
    let preserve_links = config.links();
    // Capture the negotiated checksum before `config` is consumed so the `%C`
    // renderer reports the negotiated algorithm's digest (upstream: log.c:997-1009
    // selects `file_sum_nni` under `--checksum`, else `xfer_sum_nni`).
    let always_checksum = config.checksum();
    let full_checksum_algorithm = if always_checksum {
        config.checksum_choice().file()
    } else {
        config.checksum_choice().transfer()
    };
    // upstream: generator.c:671-672 - `INFO_GTE(NAME, 2)` (i.e. `-vv`
    // or `--info=name2`) keeps emitting itemize lines for unchanged
    // entries. Thread the resolved name-level into the renderer so it
    // bypasses the empty-change-set suppression and surfaces all-dot
    // rows for unchanged dirs, files, and symlinks.
    let emit_unchanged = matches!(name_level, NameOutputLevel::UpdatedAndUnchanged);
    let out_format_context = OutFormatContext::with_is_sender(is_sender)
        .with_is_pull(is_pull)
        .with_id_preservation(preserve_owner, preserve_group)
        .with_emit_unchanged(emit_unchanged)
        .with_itemize_repeated(itemize_repeated)
        .with_escape_style(EscapeStyle::terminal(eight_bit_output))
        .with_preserve_links(preserve_links)
        .with_full_checksum(full_checksum_algorithm, always_checksum)
        .with_dry_run(dry_run);

    // upstream: log.c:614 / rput_progress() - --quiet suppresses all FINFO/progress output.
    let mut live_progress = if logging::finfo_suppressed() {
        None
    } else {
        requested_progress_mode.map(|mode| {
            with_output_writer(stdout, stderr, msgs_to_stderr, |writer| {
                LiveProgress::with_output_config(
                    writer,
                    mode,
                    human_readable_mode,
                    progress_output_config,
                )
            })
        })
    };
    if is_sender {
        live_progress = live_progress.map(LiveProgress::with_sender_named_files);
    }
    // upstream writes a local copy's header and entry lines as they happen, so
    // under `--progress` they interleave with the live progress lines instead of
    // trailing them. `--list-only`, and an `--out-format` that upstream logs
    // after the transfer, stay with the post-hoc renderer.
    if in_process_local && !list_only {
        let listing = match out_format_template {
            None => Some(LiveListing::Names {
                verbosity,
                name_level,
                name_overridden,
            }),
            Some(format) if format.logs_before_transfer() => Some(LiveListing::Formatted {
                format,
                context: &out_format_context,
            }),
            Some(_) => None,
        };
        live_progress = live_progress.map(|live| {
            live.with_local_session(LocalSessionOutput {
                banner: flist_banner,
                delta_notice: delta_notice.notice,
                itemizing: out_format_template.is_some(),
                escape: EscapeStyle::terminal(eight_bit_output),
                listing,
            })
        });
    }

    let result = {
        // upstream: log.c:548-642 rwrite() writes each line as it is produced.
        // A remote transfer does that here; the in-process local copy keeps its
        // diagnostics buffered so they merge into its post-hoc listing below.
        let _live = (is_pull || is_sender).then(|| {
            crate::frontend::progress::diagnostic::LiveDiagnostics::install(
                msgs_to_stderr,
                eight_bit_output,
            )
        });
        // The local copy prints a source operand's failed `link_stat` itself
        // and has the notices buffered before it written first, so that
        // `skipping directory` for an earlier operand stays ahead of it.
        let _flushable = in_process_local.then(|| {
            crate::frontend::progress::diagnostic::FlushableDiagnostics::install(
                msgs_to_stderr,
                eight_bit_output,
            )
        });
        let observer = live_progress
            .as_mut()
            .map(|observer| observer as &mut dyn ClientProgressObserver);
        run_client_with_observer(config, observer)
    };

    // upstream: cleanup.c:229-237 - a run that finished every entry still
    // writes its itemize lines and statistics before log_exit()'s trailer, even
    // when io_error makes the exit code non-zero; only an aborted run has none.
    let (summary, failure) = match result {
        Ok(summary) => (Some(summary), None),
        Err(mut error) => (error.take_completed_summary(), Some(error)),
    };
    if let Some(summary) = &summary {
        let live_rendered = live_progress
            .as_ref()
            .map_or_else(LiveRendered::default, LiveProgress::live_rendered);
        let suppress_updated_only_totals = itemize_changes && stats_level == 0 && verbosity == 0;

        if let Some(observer) = live_progress
            && let Err(error) = observer.finish()
        {
            let _ = with_output_writer(stdout, stderr, msgs_to_stderr, |writer| {
                writeln!(writer, "warning: failed to render progress output: {error}")
            });
        }

        // upstream: log.c:548-642 rwrite() writes each diagnostic the moment
        // it is produced, so it lands among the per-file lines rather than
        // after them. oc buffers the event stream and renders it here, so
        // the diagnostics have to be merged back in by production order.
        // This is the only place that holds both streams, so it is where the
        // stream split has to happen: `emit_transfer_summary` receives one
        // writer and can only carry the half bound for it.
        //
        // `FLOG` events stay queued - the log-file sink below takes those.
        let (interleaved, other_stream) =
            partition_by_summary_stream(drain_stamped_events_for_client(), msgs_to_stderr);
        let mut pending =
            PendingDiagnostics::new(interleaved, EscapeStyle::terminal(eight_bit_output));
        if !other_stream.is_empty() {
            let _ = render_diagnostic_events(
                &other_stream,
                stdout,
                stderr.writer_mut(),
                msgs_to_stderr,
            );
        }
        // upstream: log.c:613-614 - rwrite() returns without writing any
        // FINFO line under --quiet (FCLIENT is rewritten to FINFO first), so
        // the listing, names, itemize rows and stats never reach the client.
        // Only the diagnostics interleaved on this stream survive.
        let quiet = logging::finfo_suppressed();
        if let Err(error) = with_output_writer(stdout, stderr, msgs_to_stderr, |writer| {
            if quiet {
                return pending.finish(writer);
            }
            emit_transfer_summary(
                summary,
                verbosity,
                requested_progress_mode,
                stats_level,
                live_rendered,
                list_only,
                dry_run,
                only_write_batch,
                out_format_template,
                &out_format_context,
                name_level,
                name_overridden,
                human_readable_mode,
                suppress_updated_only_totals,
                flist_banner,
                delta_notice,
                show_copy_method,
                show_atimes,
                show_crtimes,
                EscapeStyle::terminal(eight_bit_output),
                writer,
                &mut pending,
            )
        }) {
            let _ = with_output_writer(stdout, stderr, msgs_to_stderr, |writer| {
                writeln!(
                    writer,
                    "warning: failed to render transfer summary: {error}"
                )
            });
        }

        if let Some(mut log) = log_file
            && let Err(error) = emit_log_output(EmitLogOutputParams {
                summary,
                log: &mut log,
                flog_events: logging::drain_events_coded(LogCode::Log),
                verbosity,
                stats_level,
                list_only,
                name_level,
                name_overridden,
                human_readable_mode,
                is_sender,
                is_pull,
                preserve_owner,
                preserve_group,
                itemize_repeated,
                show_atimes,
                show_crtimes,
                preserve_links,
                full_checksum_algorithm,
                always_checksum,
                dry_run,
            })
        {
            let _ = with_output_writer(stdout, stderr, msgs_to_stderr, |writer| {
                writeln!(writer, "warning: failed to append to log file: {error}")
            });
        }
    } else if let Some(observer) = live_progress
        && let Err(err) = observer.finish()
    {
        let _ = with_output_writer(stdout, stderr, msgs_to_stderr, |writer| {
            writeln!(writer, "warning: failed to render progress output: {err}")
        });
    }
    let Some(mut error) = failure else {
        // upstream: log.c:log_exit() maps the accumulated io_error /
        // got_xfer_error into RERR_* exit codes. A transfer can complete
        // its summary yet still owe a non-zero code (e.g. a receiver that
        // discarded a file because its output mkstemp() failed reports exit
        // 23 via MSG_ERROR_XFER). Honour it here instead of forcing 0.
        //
        // 430: latch the decided code at this decision site, mirroring
        // upstream's `_exit_cleanup(RERR_*)` at the error site
        // (cleanup.c:129-134). A second interrupt arriving while this code
        // propagates back to `run`'s tail then finds the latch already set
        // and cannot substitute RERR_SIGNAL.
        let code = summary
            .as_ref()
            .and_then(core::client::ClientSummary::io_error_exit_code)
            .unwrap_or(0);
        if code != 0 {
            emit_exit_diagnostic(code, is_sender, stderr);
        }
        return core::exit_code::record_exit(core::exit_code::process_latch(), code);
    };

    if let Some(unfinished) = error.take_unfinished_summary()
        && !logging::finfo_suppressed()
    {
        let events = unfinished.events();
        let _ = with_output_writer(stdout, stderr, msgs_to_stderr, |writer| {
            if list_only {
                emit_list_only(
                    events,
                    writer,
                    human_readable_mode,
                    show_atimes,
                    show_crtimes,
                    EscapeStyle::terminal(eight_bit_output),
                    out_format_context.preserve_links(),
                    &mut PendingDiagnostics::empty(),
                )
            } else if let Some(format) = out_format_template {
                emit_out_format(events, format, &out_format_context, writer)
            } else {
                Ok(())
            }
        });
    }

    // upstream: log.c:548-642 rwrite() writes each diagnostic when it is
    // produced, so one printed before the run failed precedes the failure's
    // report - e.g. the untrusted-symlink refusal (syscall.c:666-669) ahead of
    // the `change_dir#N` line of the entry it refused (main.c:810-813).
    let pending: Vec<_> = drain_stamped_events_for_client()
        .into_iter()
        .map(logging::Stamped::into_value)
        .collect();
    if !pending.is_empty() {
        let _ = render_diagnostic_events(&pending, stdout, stderr.writer_mut(), msgs_to_stderr);
    }

    // upstream: cleanup.c:243-247 - after the peer's MSG_ERROR_EXIT only a
    // `--log-file` run without `--info=stats` still calls log_exit().
    let trailer =
        !error.ended_by_peer_error_exit() || (has_log_file && verbosity == 0 && stats_level == 0);
    emit_error_report(&error, trailer, stderr);
    // 430: latch the decided error code at the site that maps it, so a
    // second interrupt during unwinding cannot overwrite it with
    // RERR_SIGNAL (upstream: cleanup.c:129-134).
    core::exit_code::record_exit(core::exit_code::process_latch(), error.exit_code())
}

/// Prints a failed run's report: any report another process printed first,
/// then this one's cause line and exit trailer.
///
/// upstream: a forked pull client's receiver reports and exits before the
/// generator, its parent, does (main.c:1141 do_recv()).
fn emit_error_report<Err>(
    error: &core::client::ClientError,
    trailer: bool,
    stderr: &mut MessageSink<Err>,
) where
    Err: Write,
{
    if let Some(earlier) = error.preceding() {
        emit_error_report(earlier, true, stderr);
    }
    // upstream: a remote shell's own stderr reaches the terminal untouched,
    // ahead of the client's report (cleanup.c:165-171).
    if let Some(text) = error.shell_stderr() {
        let _ = stderr.writer_mut().write_all(text.as_bytes());
    }
    // upstream: an unprefixed rprintf(FERROR, ...) cause that precedes the
    // log_exit() trailer, e.g. xattrs.c:1300-1305 get_stat_xattr(). Each
    // upstream call is its own escaped line (log.c:650, main.c:1781-1782).
    for line in error.cause_lines() {
        let _ = stderr.write_escaped_line(line);
    }
    // upstream: rprintf(FERROR, RSYNC_NAME ": ...") lines that precede
    // the log_exit() trailer, e.g. io.c:304-309 whine_about_eof().
    let program = stderr.brand().client_program_name();
    for line in error.program_lines() {
        let _ = stderr.write_escaped_line(&format!("{program}: {line}"));
    }
    if trailer {
        let message: &Message = error.message();
        emit_message_with_fallback(
            message,
            "rsync error: client functionality is unavailable in this build (code 1)",
            stderr,
        );
    }
    // upstream: cleanup.c:242-274 - a failed wait for the peer's exit prints
    // after log_exit()'s trailer, e.g. io.c:982-989 `read error`.
    if let Some(line) = error.trailing_program_line() {
        let program = stderr.brand().client_program_name();
        let _ = stderr.write_escaped_line(&format!("{program}: {line}"));
    }
    if let Some(line) = error.trailing_cause_line() {
        let _ = stderr.write_escaped_line(line);
    }
}

/// Prints the closing `rsync error: ... (code N)` line a remote transfer owes
/// when it finished its run but still exits non-zero.
///
/// The per-file causes already reached the terminal; this is the summary line
/// upstream's `log_exit()` adds on the client. A pushing client is the sender,
/// a pulling client's main process is the generator, and `who_am_i()` tags the
/// line accordingly. `RERR_VANISHED` renders as a warning, as upstream does.
///
/// # Upstream Reference
///
/// - `log.c:1220-1246` - `log_exit()` prints `rsync error: %s (code %d) at
///   %s(%d) [%s=%s]` for any non-zero code
/// - `main.c:1534` - the push client's `client_run()` exit (`[sender]`)
/// - `main.c:2200` - the pull client's exit after `do_recv()` (`[generator]`)
fn emit_exit_diagnostic<Err>(code: i32, is_sender: bool, stderr: &mut MessageSink<Err>)
where
    Err: Write,
{
    let Some(message) = Message::from_exit_code(code) else {
        return;
    };
    let role = if is_sender {
        Role::Sender
    } else {
        Role::Generator
    };
    let message = message
        .with_source(core::tracked_message_source!())
        .with_role(role);
    let fallback = message.clone().with_brand(stderr.brand()).to_string();
    emit_message_with_fallback(&message, &fallback, stderr);
}

/// Parameters for writing transfer output to a log file.
struct EmitLogOutputParams<'a> {
    summary: &'a ClientSummary,
    log: &'a mut LogFileConfig,
    /// FLOG-classified diagnostic events consumed from the thread-local queue
    /// (e.g. `building file list`, flist.c:2848). These lines belong to the
    /// log file only (upstream: log.c:600-603).
    flog_events: Vec<logging::DiagnosticEvent>,
    verbosity: u8,
    stats_level: u8,
    list_only: bool,
    name_level: NameOutputLevel,
    name_overridden: bool,
    human_readable_mode: HumanReadableMode,
    /// Whether the local client is the sender. Threaded through so the
    /// itemize direction arrow matches upstream `log.c:1019-1022`.
    is_sender: bool,
    /// Whether the transfer is a pull; drives the `%o` operation word.
    is_pull: bool,
    /// `-o`/`-g` (upstream uid_ndx/gid_ndx): gate the numeric `%U`/`%G`.
    preserve_owner: bool,
    preserve_group: bool,
    /// `-ii` (the `-i` flag repeated) - upstream `stdout_format_has_i > 1`.
    /// Forces unchanged itemize rows in the log file as it does on stdout.
    itemize_repeated: bool,
    /// `-U`/`--atimes`: render the ATIME column in `--list-only` log output.
    show_atimes: bool,
    /// `--crtimes`: render the CRTIME column in `--list-only` log output.
    show_crtimes: bool,
    /// `--links` / `-l`: whether symlink rows in `--list-only` log output get
    /// the ` -> <target>` arrow (upstream: generator.c:1661-1662).
    preserve_links: bool,
    /// Negotiated `%C` checksum algorithm (upstream: log.c:997-1009).
    full_checksum_algorithm: StrongChecksumAlgorithm,
    /// `--checksum` / `-c` (upstream `always_checksum`), gating `%C` for
    /// untransferred regular files.
    always_checksum: bool,
    /// `--dry-run` / `-n`: `%b` and `%c` render 0 (upstream sender.c:698-699).
    dry_run: bool,
}

/// Writes the transfer summary to the configured log file.
fn emit_log_output(params: EmitLogOutputParams<'_>) -> io::Result<()> {
    let EmitLogOutputParams {
        summary,
        log,
        flog_events,
        verbosity,
        stats_level,
        list_only,
        name_level,
        name_overridden,
        human_readable_mode,
        is_sender,
        is_pull,
        preserve_owner,
        preserve_group,
        itemize_repeated,
        show_atimes,
        show_crtimes,
        preserve_links,
        full_checksum_algorithm,
        always_checksum,
        dry_run,
    } = params;
    // upstream: generator.c:671-672 - mirror the `INFO_GTE(NAME, 2)` arm of
    // the itemize emit gate in the log-file renderer so `-vv` / `--info=name2`
    // surfaces unchanged entries in the log alongside stdout. The `-ii`
    // (`stdout_format_has_i > 1`) arm forces them independently of `-vv`.
    let emit_unchanged = matches!(name_level, NameOutputLevel::UpdatedAndUnchanged);
    let context = OutFormatContext::with_is_sender(is_sender)
        .with_is_pull(is_pull)
        .with_id_preservation(preserve_owner, preserve_group)
        .with_emit_unchanged(emit_unchanged)
        .with_itemize_repeated(itemize_repeated)
        .with_escape_style(EscapeStyle::passthrough())
        .with_preserve_links(preserve_links)
        .with_full_checksum(full_checksum_algorithm, always_checksum)
        .with_dry_run(dry_run);
    // upstream: log.c:588-603 - FLOG messages are written to the log file
    // before any client-stream output and never reach stdout. The queue holds
    // them in emission order, so "building file list" (flist.c:2848) or
    // "receiving file list" (flist.c:3226) precedes the per-file lines.
    for event in &flog_events {
        match event {
            logging::DiagnosticEvent::Info { message, .. }
            | logging::DiagnosticEvent::Debug { message, .. } => writeln!(log.file, "{message}")?,
            // A byte-faithful notice reaches the log file as raw bytes; the
            // `LogFileWriter` escapes them once with its own log-file style
            // (upstream: log.c:202 `logit()`), so the filename operand survives
            // and a control byte cannot forge a log line. The message boundary
            // is one `write`, so append the record's newline and write it whole.
            logging::DiagnosticEvent::Bytes { message, .. } => {
                let mut line = message.clone();
                line.push(b'\n');
                log.file.write_all(&line)?;
            }
        }
    }
    // The FCLIENT "sending incremental file list" banner is stdout only;
    // upstream's parallel "building file list" line (flist.c:2848) is an FLOG
    // log-file message consumed from the FLOG event queue above.
    emit_transfer_summary(
        summary,
        verbosity,
        None,
        stats_level,
        LiveRendered::default(),
        list_only,
        false, // dry_run
        false, // only_write_batch
        Some(&log.format),
        &context,
        name_level,
        name_overridden,
        human_readable_mode,
        false,
        // Both client banners are stdout-only (upstream FCLIENT/FINFO); the
        // log file's own "building file list" line (flist.c:2848, FLOG) is
        // replayed from the FLOG queue above.
        FlistBanner::None,
        // The delta-transmission notice and match_report `total:` line are
        // stdout-only diagnostics (upstream FINFO); the log file is fed from the
        // FLOG queue above, so suppress them here.
        DeltaTransmissionSummary::default(),
        // The `Copy method` line is a stdout-only `--info=copy` nicety; keep it
        // out of the log file.
        false,
        show_atimes,
        show_crtimes,
        // upstream: log.c:193 `logit()` writes the log line through
        // `filtered_fwrite(.., use_isprint=0, escape_c1=1, ..)` - a fixed pair
        // that `--8-bit-output` does not reach, so a name carrying `ESC`, a
        // newline or an 8-bit CSI cannot forge a log line (CWE-117) while DEL
        // and 0xA0-0xFF stay verbatim.
        EscapeStyle::passthrough(),
        &mut log.file,
        // The log file is fed from the FLOG queue above, not from the
        // client-stream diagnostics, so there is nothing to interleave here.
        &mut PendingDiagnostics::empty(),
    )?;
    // upstream: cleanup.c:243-247 gates log_exit() on
    // `logfile_name && (am_server || !INFO_GTE(STATS, 1))`, and log_exit()
    // writes the FLOG-only totals trailer
    // `sent %s bytes  received %s bytes  total size %s` via `big_num()`
    // (plain digits, inums.h:19-23) at log.c:1224-1229. A `-v`/`--stats` run
    // raises STATS >= 1 and mirrors the FINFO trailer into the log instead
    // (rendered by emit_transfer_summary above). A run that a signal ended has
    // an exit code, which opens the gate at every STATS level, and the sender
    // writes the totals for it too (log.c:1220).
    if summary.interrupted() || (verbosity == 0 && stats_level == 0) {
        writeln!(
            log.file,
            "sent {} bytes  received {} bytes  total size {}",
            summary.bytes_sent(),
            summary.bytes_received(),
            summary.total_source_bytes(),
        )?;
    }
    log.file.flush()
}
