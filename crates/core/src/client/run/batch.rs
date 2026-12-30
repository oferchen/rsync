//! Batch mode support for client transfers.
//!
//! Handles both writing batch files during a transfer and replaying
//! previously recorded batch files. Mirrors upstream `main.c:read_batch()`
//! for replay and, for a local copy only, `main.c:400-409` for the stats
//! trailer.

use std::path::Path;
use std::sync::{Arc, Mutex};

use engine::batch::{BatchConfig, BatchStats, BatchWriter};
use engine::local_copy::DestinationConflict;
use protocol::filters::{FilterRuleWireFormat, RuleType};

use crate::message::Role;
use crate::rsync_error;

use super::super::config::{ClientConfig, FilterRuleSpec, StrongChecksumAlgorithm};
use super::super::error::{
    ClientError, cause_line_error, connection_unexpectedly_closed_error, local_abort_error,
    remote_exit_error,
};
use super::super::remote;
use super::super::remote::reporting_side::merge_stop_error;
use super::super::summary::{ClientEvent, ClientSummary};

/// Validates that `--read-batch` is not combined with remote destinations
/// and dispatches to [`replay_batch`] when in read mode.
///
/// Returns `Some(Ok(...))` for replay, `Some(Err(...))` for validation
/// failure, or `None` when the config is in write mode (caller should
/// proceed with the normal transfer).
pub(crate) fn handle_batch_read(
    batch_cfg: &BatchConfig,
    config: &ClientConfig,
) -> Option<Result<ClientSummary, ClientError>> {
    if !batch_cfg.is_read_mode() {
        return None;
    }

    // upstream: main.c:1670-1675 - only the destination (`argv[argc-1]`) is
    // checked; every earlier operand is dropped unread.
    let has_remote_dest = config
        .transfer_args()
        .last()
        .is_some_and(|arg| remote::operand_is_remote(arg) || remote::is_daemon_operand(arg));
    if has_remote_dest {
        return Some(Err(ClientError::new(
            super::super::FEATURE_UNAVAILABLE_EXIT_CODE,
            rsync_error!(
                super::super::FEATURE_UNAVAILABLE_EXIT_CODE,
                "remote destination is not allowed with --read-batch"
            )
            .with_role(Role::Client),
        )));
    }

    Some(replay_batch(batch_cfg, config))
}

/// Refuses an explicit `--checksum-choice` or `--compress-choice` that a local
/// copy recording a batch cannot negotiate.
///
/// upstream: compat.c:418-420 getenv_nstr() pins both lists to the old-style
/// choice (`md5`, `md4` below protocol 30, and `zlib`) while `write_batch` is
/// set, and the forked local server child validates the forced choices against
/// them (checksum.c:221-222, compat.c:198-199) in setup_protocol(), checksum
/// first (compat.c:855-856). It prints the refusal and exits `RERR_UNSUPPORTED`
/// as `[Receiver]` (compat.c:452-455); the sending parent then meets the
/// closed pipe before reading a byte and exits `RERR_STREAMIO` (io.c:305-309).
///
/// Run before the batch files are opened, so a refused copy leaves none
/// behind instead of upstream's truncated recording.
pub(crate) fn refuse_local_batch_choices(config: &ClientConfig) -> Result<(), ClientError> {
    let protocol = config
        .protocol_version()
        .unwrap_or(protocol::ProtocolVersion::NEWEST);
    let refused = refused_checksum_choice(config, protocol)
        .map(|choice| protocol::choice_refused_error("checksum", &choice))
        .or_else(|| {
            refused_compress_choice(config)
                .map(|choice| protocol::choice_refused_error("compress", &choice))
        });
    match refused {
        None => Ok(()),
        Some(error) => {
            let receiver = cause_line_error(
                error.to_string(),
                crate::exit_code::ExitCode::Unsupported,
                Role::PreForkReceiver,
            );
            Err(connection_unexpectedly_closed_error(
                0,
                crate::exit_code::ExitCode::StreamIo,
                Role::Sender,
            )
            .after(receiver))
        }
    }
}

/// Returns the explicit checksum choice the pinned batch list lacks.
///
/// An `auto` component resolves to the implied old-style checksum
/// (checksum.c:154-168), which the pinned list always holds.
fn refused_checksum_choice(
    config: &ClientConfig,
    protocol: protocol::ProtocolVersion,
) -> Option<String> {
    let pinned = if protocol.as_u8() >= 30 {
        StrongChecksumAlgorithm::Md5
    } else {
        StrongChecksumAlgorithm::Md4
    };
    let choice = config.checksum_choice();
    let listed =
        |algorithm| matches!(algorithm, StrongChecksumAlgorithm::Auto) || algorithm == pinned;
    (!listed(choice.transfer()) || !listed(choice.file())).then(|| choice.to_argument())
}

/// Returns the explicit compress choice other than the pinned `zlib`.
fn refused_compress_choice(config: &ClientConfig) -> Option<String> {
    let request = config.compress_request();
    let refused = request
        .pinned_codec()
        .is_some_and(|codec| codec != protocol::CompressionAlgorithm::Zlib);
    refused
        .then(|| request.choice().map(str::to_owned))
        .flatten()
}

/// Creates a [`BatchWriter`] for recording a transfer to a batch file.
///
/// The writer creates the `.sh` and the batch file now and writes the script
/// once the protocol is set up, as upstream's `open_batch_files()` and
/// `write_batch_shell_file()` do.
///
/// upstream: batch.c:256-259, 270-273 - a `.sh` open failure exits
/// `RERR_FILESELECT` (3), a batch file open failure `RERR_FILEIO` (11).
pub(crate) fn create_batch_writer(
    batch_cfg: &BatchConfig,
    config: &ClientConfig,
) -> Result<Arc<Mutex<BatchWriter>>, ClientError> {
    let writer_cfg = batch_cfg
        .clone()
        .with_filter_rules(batch_filter_lines(
            config.filter_rules(),
            config.delete_excluded(),
        )?)
        // upstream: batch.c:235,237-238 - the filter heredoc honors eol_nulls
        // (--from0), NUL-terminating rules and appending ";\n".
        .with_eol_nulls(config.from0());
    BatchWriter::new(writer_cfg)
        .map(|writer| Arc::new(Mutex::new(writer)))
        .map_err(|e| {
            let code = match e {
                engine::batch::BatchError::ScriptFileUnusable(_) => 3,
                engine::batch::BatchError::BatchFileUnusable(_) => 11,
                _ => 1,
            };
            ClientError::new(code, rsync_error!(code, "{}", e).with_role(Role::Client))
        })
}

/// Builds the data-stream-affecting [`engine::batch::BatchFlags`] from the
/// active config.
///
/// The same flag set is recorded on `--write-batch` and reconciled on
/// `--read-batch`, so both paths derive it identically from the current
/// options. Mirrors upstream `batch.c:97-113 write_stream_flags()`.
pub(crate) fn config_batch_flags(config: &ClientConfig) -> engine::batch::BatchFlags {
    #[cfg(all(unix, feature = "xattr"))]
    let preserve_xattrs = config.preserve_xattrs();
    #[cfg(not(all(unix, feature = "xattr")))]
    let preserve_xattrs = false;

    #[cfg(all(any(unix, windows), feature = "acl"))]
    let preserve_acls = config.preserve_acls();
    #[cfg(not(all(any(unix, windows), feature = "acl")))]
    let preserve_acls = false;

    engine::batch::BatchFlags {
        recurse: config.recursive(),
        preserve_uid: config.preserve_owner(),
        preserve_gid: config.preserve_group(),
        preserve_links: config.links(),
        preserve_devices: config.preserve_devices(),
        preserve_hard_links: config.preserve_hard_links(),
        always_checksum: config.checksum(),
        xfer_dirs: config.dirs(),
        // upstream: batch.c:68 - do_compression is bit 8 in stream flags, set
        // whenever compression is active (batch.c:96-113 write_stream_flags()
        // gates the bit on protocol >= 29, which BatchFlags::to_bitmap applies).
        // Upstream tees the raw wire bytes to batch_fd via
        // write_batch_monitor_in in io.c:read_buf(), so a batch recorded under
        // -z carries token.c:send_deflated_token() framing and the header must
        // advertise it. The codec is always zlib: compat.c:419 getenv_nstr()
        // pins the compression list to "zlib" while write_batch is set.
        do_compression: config.compress(),
        // upstream: batch.c:69,101-103 - bit 9 records tweaked_iconv
        // (iconv_opt != NULL). --no-iconv and an unset --iconv both leave
        // iconv_opt NULL, so only an explicit charset request sets the bit.
        iconv: !config.iconv().is_unspecified() && !config.iconv().is_disabled(),
        preserve_acls,
        preserve_xattrs,
        inplace: config.inplace(),
        // upstream: batch.c:101-102 - `tweaked_append = append_mode == 1;
        // tweaked_append_verify = append_mode == 2;`: one bit per mode.
        append: config.append() && !config.append_verify(),
        append_verify: config.append_verify(),
    }
}

/// Writes the batch header containing stream flags before the transfer begins.
pub(crate) fn write_batch_header(
    writer: &Arc<Mutex<BatchWriter>>,
    config: &ClientConfig,
) -> Result<(), ClientError> {
    let batch_flags = config_batch_flags(config);

    let mut w = writer.lock().map_err(|_| {
        ClientError::new(
            1,
            rsync_error!(1, "batch writer lock poisoned").with_role(Role::Client),
        )
    })?;
    w.write_header(batch_flags).map_err(|e| match e {
        // upstream: batch.c:226-229 - the bare refusal, RERR_SYNTAX.
        engine::batch::BatchError::FilterRuleRefused(msg) => {
            ClientError::new(1, rsync_error!(1, "{}", msg).with_role(Role::Client))
        }
        // upstream: batch.c:344-347 - a `.sh` write error is RERR_FILEIO.
        engine::batch::BatchError::BatchFileUnusable(msg) => {
            ClientError::new(11, rsync_error!(11, "{}", msg).with_role(Role::Client))
        }
        other => {
            let msg = format!("failed to write batch header: {other}");
            ClientError::new(1, rsync_error!(1, "{}", msg).with_role(Role::Client))
        }
    })
}

/// Flushes the batch file, optionally appending the stats trailer first. The
/// replay script was already written with the header.
///
/// `write_trailer` says whether this call owns the batch trailer - the five
/// varlong30 stats of upstream `main.c:396-405` plus, at protocol >= 31, the
/// goodbye `NDX_DONE`. Only the local-copy path does, because it has no protocol stream to record
/// from. Every remote transfer produces the trailer inside the transfer layer,
/// where upstream produces it too:
///
/// - PUSH: `handle_stats(-1)` writes the stats to `batch_fd` before
///   `read_final_goodbye()` tees the goodbye `NDX_DONE` (`main.c:1485-1487`).
/// - PULL: both the stats (`main.c:390-399`) and the goodbye `NDX_DONE`
///   (`main.c:974`) arrive over the wire, so the read tee records them.
///
/// Appending a second copy here would leave the batch with a trailer upstream
/// `--read-batch` cannot parse: its `read_final_goodbye()` reads one `NDX_DONE`
/// too many and aborts with `RERR_PROTOCOL`.
pub(crate) fn finalize_batch(
    writer_arc: &Arc<Mutex<BatchWriter>>,
    batch_cfg: &BatchConfig,
    summary: &ClientSummary,
    write_trailer: bool,
) -> Result<(), ClientError> {
    {
        let mut writer = writer_arc.lock().map_err(|_| {
            ClientError::new(
                1,
                rsync_error!(1, "batch writer lock poisoned").with_role(Role::Client),
            )
        })?;

        if write_trailer {
            // upstream: main.c:400-409 - write_varlong30(batch_fd, stats.total_read, 3)
            let proto = batch_cfg.protocol_version;
            let stats = BatchStats {
                total_read: summary.bytes_received() as i64,
                total_written: summary.bytes_sent() as i64,
                total_size: summary.total_source_bytes() as i64,
                flist_buildtime: if proto >= 29 {
                    Some(summary.file_list_generation_time().as_millis() as i64)
                } else {
                    None
                },
                flist_xfertime: if proto >= 29 {
                    Some(summary.file_list_transfer_time().as_millis() as i64)
                } else {
                    None
                },
            };
            if let Err(e) = writer.write_stats(&stats) {
                let msg = format!("failed to write batch stats: {e}");
                return Err(ClientError::new(
                    1,
                    rsync_error!(1, "{}", msg).with_role(Role::Client),
                ));
            }

            // upstream: main.c:990-992 read_final_goodbye() - the sender
            // echoes the goodbye NDX_DONE (a single 0x00 byte) only at
            // protocol >= 31. An older batch ends at the stats, and a 3.x
            // reader at 30 rejects the extra byte ("Invalid packet at end of
            // run", main.c:1219-1222).
            if proto >= 31
                && let Err(e) = writer.write_data(&[0x00])
            {
                let msg = format!("failed to write batch goodbye NDX_DONE: {e}");
                return Err(ClientError::new(
                    1,
                    rsync_error!(1, "{}", msg).with_role(Role::Client),
                ));
            }
        }

        if let Err(e) = writer.flush() {
            let msg = format!("failed to flush batch file: {e}");
            return Err(ClientError::new(
                1,
                rsync_error!(1, "{}", msg).with_role(Role::Client),
            ));
        }
    }

    Ok(())
}

/// Lists the filter rules the `.sh` here-doc replays, one entry per rule
/// without its terminator.
///
/// Each entry is what upstream's `write_filter_rules()` writes for one
/// `filter_list` entry: `get_rule_prefix(ent, "- ", 0, ..)`, the pattern and
/// a `/` for a directory rule. The rules are first projected onto the list
/// upstream holds when `setup_protocol()` writes the script:
///
/// - `-C` rules are absent: `send_filter_list()` adds them after the script
///   is written (exclude.c:1971-1975, 1982-1987; compat.c:863).
/// - `!` never reaches it: the parser drops the rules it clears
///   (exclude.c:1540-1551).
/// - a merge rule's `e` modifier becomes an exclude of the merge file's
///   basename ahead of the merge rule, which loses the modifier
///   (exclude.c:1558-1572).
///
/// A pattern containing a newline is kept here: the script writer refuses it
/// where upstream does, after writing the rules before it.
///
/// # Upstream Reference
///
/// - `batch.c:213-240`: `write_filter_rules()`.
/// - `exclude.c:1844-1905`: `get_rule_prefix()` with `for_xfer` clear.
fn batch_filter_lines(
    rules: &[FilterRuleSpec],
    delete_excluded: bool,
) -> Result<Vec<Vec<u8>>, ClientError> {
    let listed: Vec<FilterRuleSpec> = rules
        .iter()
        .filter(|rule| !rule.is_cvs_origin())
        .cloned()
        .collect();
    let mut filter_list = Vec::new();
    for rule in remote::flags::build_wire_format_rules(&listed, delete_excluded)? {
        match rule.rule_type {
            RuleType::DirMerge if rule.exclude_from_merge => {
                if let Some(name) = Path::new(&rule.pattern).file_name() {
                    filter_list.push(FilterRuleWireFormat {
                        rule_type: RuleType::Exclude,
                        pattern: name.to_os_string(),
                        ..FilterRuleWireFormat::default()
                    });
                }
                filter_list.push(FilterRuleWireFormat {
                    exclude_from_merge: false,
                    ..rule
                });
            }
            _ => filter_list.push(rule),
        }
    }

    Ok(filter_list
        .iter()
        .map(protocol::filters::serialize_rule_local)
        .collect())
}

/// Replay a batch file by driving the real receiver pipeline over the
/// recorded stream.
///
/// Mirrors upstream `--read-batch`: the batch file becomes the receiving
/// client's `f_in` (`main.c:674-686`) and the ordinary receiver decodes the
/// recorded file list and delta stream (`main.c:1527 do_recv()`), with the
/// generator's consumer-less `f_out` swallowed by a discard sink. The
/// receiver's negotiated state (protocol, compat flags, checksum seed) is
/// pinned from the batch header instead of a live handshake
/// (`compat.c:610-619 setup_protocol()` under `read_batch`).
fn replay_batch(
    batch_cfg: &BatchConfig,
    config: &ClientConfig,
) -> Result<ClientSummary, ClientError> {
    // upstream: main.c:1670-1673 - with --read-batch no source is specified;
    // the destination is the last (and only counted) operand.
    let dest_root = config
        .transfer_args()
        .last()
        .cloned()
        .unwrap_or_else(|| std::ffi::OsString::from("."));

    // upstream: batch.c:120 check_batch_flags() reconciles the active options
    // against the batch header during replay, so carry the current flag state
    // into the reader.
    let active_flags = config_batch_flags(config);
    let replay_cfg = batch_cfg.clone().with_active_flags(active_flags);

    let mut reader = engine::batch::BatchReader::new(replay_cfg).map_err(map_batch_error)?;
    // upstream: main.c:2158-2159 read_stream_flags(batch_fd), then
    // compat.c:610-619 setup_protocol() reads protocol/compat/seed back from
    // the batch fd; the reader's single header parse covers both, and rejects
    // a too-new batch protocol with RERR_PROTOCOL (compat.c:615-619).
    let stream_flags = reader.read_header().map_err(map_batch_error)?;

    let replay_flags =
        reconcile_with_batch(stream_flags, active_flags, reader.config().protocol_version)?;

    let header = reader.header().cloned().ok_or_else(|| {
        ClientError::new(
            1,
            rsync_error!(1, "batch header missing after read").with_role(Role::Client),
        )
    })?;
    let body = reader.into_body().map_err(map_batch_error)?;
    #[cfg(test)]
    let body = tests::tap_replay_body(body);

    let compat_flags = header
        .compat_flags
        .map(|bits| protocol::CompatibilityFlags::from_bits(bits as u32));
    let server_config = build_replay_server_config(config, dest_root, &replay_flags, compat_flags)?;

    let mut ctx = crate::server::ReceiverContext::for_batch_replay(&header, server_config)
        .map_err(|e| {
            // upstream: compat.c:631-644 - a protocol outside the supported
            // bounds aborts with exit_cleanup(RERR_PROTOCOL).
            ClientError::new(2, rsync_error!(2, "{}", e).with_role(Role::Client))
        })?;

    let start = std::time::Instant::now();
    let stats = match ctx.run_local_replay(body, None) {
        Ok(stats) => stats,
        Err(error) => {
            let lost_place = transfer::ReplayStreamError::from_io(&error).is_some();
            let error = map_replay_error(error);
            return Err(if lost_place && (config.dry_run() || config.list_only()) {
                error.with_unfinished_summary(unfinished_replay(&ctx, start.elapsed()))
            } else {
                error
            });
        }
    };

    // upstream: main.c:384-395 - the --read-batch side surfaces the replayed
    // totals through output_summary(). The receiver ran for real, so reuse the
    // pull receiver's stats conversion (including the io_error -> exit-code
    // mapping of cleanup.c:229-237).
    let mut summary = remote::daemon_transfer::convert_server_stats_to_summary(
        crate::server::ServerStats::Receiver(stats),
        start.elapsed(),
    );
    // upstream: compat.c:610 - a replay runs at the protocol the batch was
    // recorded under, which gates the protocol-dependent --stats lines
    // (main.c:456-470).
    summary.set_protocol_version(ctx.protocol().as_u8());

    // A custom `--out-format` made the replay receiver buffer one
    // metadata-bearing itemize event per transferred row instead of printing
    // its own line; hand each to the CLI's out-format renderer, exactly as the
    // daemon/SSH pull drivers drain their itemize sink. Empty for plain
    // `-v`/`-i` (those printed their own output during the replay).
    let events = drain_replay_events(&ctx);
    // A `--list-only` summary already carries the listing as its events.
    if !events.is_empty() && !config.list_only() {
        summary = summary.with_events(events);
    }

    Ok(summary)
}

/// The buffered `--out-format` rows of a replay as client events.
fn drain_replay_events(ctx: &crate::server::ReceiverContext) -> Vec<ClientEvent> {
    use crate::server::ItemizeCallback as _;

    let mut itemize_sink = remote::itemize_sink::ItemizeEventSink::new(true);
    for row in ctx.drain_event_rows() {
        itemize_sink.on_itemize_row(&row.as_row());
    }
    itemize_sink.take_events()
}

/// What a replay that lost its place in the batch had listed or logged by then:
/// the listing under `--list-only`, else the `--out-format` rows.
fn unfinished_replay(
    ctx: &crate::server::ReceiverContext,
    elapsed: std::time::Duration,
) -> ClientSummary {
    let listing = remote::daemon_transfer::convert_server_stats_to_summary(
        crate::server::ServerStats::Receiver(crate::server::TransferStats {
            list_only_entries: ctx.unfinished_listing(),
            ..Default::default()
        }),
        elapsed,
    );
    let rows = drain_replay_events(ctx);
    if listing.events().is_empty() {
        listing.with_events(rows)
    } else {
        listing
    }
}

/// Maps a failed replay of the recorded stream onto upstream's exit codes.
///
/// upstream: a replay is `do_recv()` over the batch fd, so a protocol
/// violation in the recorded delta - receiver.c:612-616 `Invalid block index`,
/// say - ends on the receiver's own diagnostic with
/// `exit_cleanup(RERR_PROTOCOL)` (exit 2). A filter file that ends the run
/// exits RERR_FILEIO (11). Every other failure keeps the generic replay-failure
/// code, except a shutdown signal, which ends the replay on the bare
/// `RERR_SIGNAL` (20) trailer as rsync.c:927 `exit_cleanup(RERR_SIGNAL)` does,
/// and a destination main.c `get_local_name()` refuses, which the lone receiver
/// reports as on a pull.
fn map_replay_error(e: std::io::Error) -> ClientError {
    if DestinationConflict::of(&e).is_some()
        || transfer::DestRootMkdirError::of(&e).is_some()
        || transfer::DestRootSelectError::of(&e).is_some()
    {
        return remote::reporting_side::local_failure_error(
            &e,
            None,
            remote::reporting_side::ReportingSide::PreFork,
            0,
            None,
        );
    }
    if transfer::shared::is_signal_shutdown(&e) {
        return local_abort_error(&e, crate::exit_code::ExitCode::Signal, Role::Client);
    }
    if e.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::ProtocolViolation,
        >,
    ) {
        return ClientError::new(2, rsync_error!(2, "{}", e).with_role(Role::Client));
    }
    if let Some(replay) = transfer::ReplayStreamError::from_io(&e) {
        return replay_stream_error(replay);
    }
    // The replay reads per-directory filter files only in its delete pass.
    if let Some(stop) = filters::PerDirMergeStop::of(&e) {
        return merge_stop_error(stop, Role::Generator);
    }
    let msg = format!("batch replay failed: {e}");
    ClientError::new(1, rsync_error!(1, "{}", msg).with_role(Role::Client))
}

/// Reports a replay that lost its place in the batch, with the lines and the
/// exit code of upstream's two processes.
///
/// The receiver prints the cause. While rows are read it then sends its code to
/// the generator, which ends the run with that code and prints nothing, unless
/// the code is one of those `cleanup.c` leaves to the closed pipe. After the
/// rows (`shutting_down`) it never sends one: from protocol 31 on the generator
/// is still reading and finds the pipe closed, below it takes the receiver's
/// status when it waits for it.
///
/// A batch that ends inside a row makes rsync 3.5.2 wait for ever: io.c's
/// `perform_io()` drops `batch_fd` and never raises the end of file. There is
/// no code to match, so the run ends here as io.c:305-309 `whine_about_eof()`
/// reports a closed stream.
fn replay_stream_error(error: &transfer::ReplayStreamError) -> ClientError {
    use crate::exit_code::ExitCode;
    use transfer::ReplayStreamFault;

    let closed =
        |role| connection_unexpectedly_closed_error(error.bytes_read(), ExitCode::StreamIo, role);
    let (line, code) = match error.fault() {
        ReplayStreamFault::Eof => return closed(Role::Receiver),
        ReplayStreamFault::EofInFileList => return batch_ended_before_rows(),
        // upstream: the generator ends the run and kills the receiver.
        ReplayStreamFault::GeneratorProtocol(line) => {
            return remote_exit_error(ExitCode::Signal1, Role::Receiver)
                .with_exit_code(ExitCode::Protocol)
                .after(cause_line_error(
                    line.clone(),
                    ExitCode::Protocol,
                    Role::Generator,
                ));
        }
        ReplayStreamFault::Protocol(line) => (line, ExitCode::Protocol),
        ReplayStreamFault::Stream(line) => (line, ExitCode::StreamIo),
    };
    let receiver = cause_line_error(line.clone(), code, Role::Receiver);
    if error.at_goodbye() && error.protocol() < 31 {
        remote_exit_error(code, Role::Generator).after(receiver)
    } else if error.at_goodbye() || code == ExitCode::StreamIo {
        closed(Role::Generator).after(receiver)
    } else {
        receiver
    }
}

/// Reconciles the invocation's options with the batch header's stream flags,
/// printing the reconcile notices, and returns the options the replay runs
/// with.
///
/// upstream: compat.c:647-648 - setup_protocol() calls check_batch_flags()
/// under read_batch. Visited mismatches are forced to the batch's value; an
/// --iconv mismatch is fatal (RERR_SYNTAX, via the FlagMismatch arm of
/// map_batch_error).
fn reconcile_with_batch(
    recorded: engine::batch::BatchFlags,
    active: engine::batch::BatchFlags,
    protocol_version: i32,
) -> Result<engine::batch::BatchFlags, ClientError> {
    let reconciled = engine::batch::check_batch_flags(recorded, active, protocol_version)
        .map_err(map_batch_error)?;
    // upstream: batch.c:143-147 - the notices are `INFO_GTE(MISC, 1)` output.
    if logging::info_gte(logging::InfoFlag::Misc, 1) {
        for message in &reconciled.notices {
            println!("{message}");
        }
    }
    Ok(reconciled.flags)
}

/// The end of a batch in its header or file list, which upstream reads before
/// do_recv() forks.
///
/// upstream: io.c:305-309 `whine_about_eof()`. The count is always 0: bytes
/// read from `batch_fd` are not added to `stats.total_read`.
fn batch_ended_before_rows() -> ClientError {
    connection_unexpectedly_closed_error(
        0,
        crate::exit_code::ExitCode::StreamIo,
        Role::PreForkReceiver,
    )
}

/// Maps a batch open/header/reconcile error onto upstream's exit codes.
fn map_batch_error(e: engine::batch::BatchError) -> ClientError {
    match e {
        engine::batch::BatchError::Io(ref io_err)
            if io_err.kind() == std::io::ErrorKind::UnexpectedEof =>
        {
            batch_ended_before_rows()
        }
        // upstream: batch.c:137-142 - an --iconv mismatch aborts with
        // RERR_SYNTAX (exit 1) printing the bare reconcile message.
        engine::batch::BatchError::FlagMismatch(msg) => {
            ClientError::new(1, rsync_error!(1, "{}", msg).with_role(Role::Client))
        }
        // upstream: compat.c:615-619 setup_protocol() - a batch recorded with
        // a protocol newer than this build supports aborts with
        // exit_cleanup(RERR_PROTOCOL) (exit 2), printing the bare "too new"
        // diagnostic rather than the generic replay-failure message. The
        // reader tags this case with protocol::ProtocolViolation; detect it
        // and mirror the exit code and message exactly.
        engine::batch::BatchError::Io(ref io_err)
            if io_err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >,
            ) =>
        {
            ClientError::new(2, rsync_error!(2, "{}", io_err).with_role(Role::Client))
        }
        // upstream: batch.c:272,281 - a batch file that cannot be opened, or
        // that resolves to a non-regular node, aborts with
        // `exit_cleanup(RERR_FILEIO)` (exit 11) and prints the bare
        // `Batch file ...` line. The generic arm below would report exit 1
        // under a "batch replay failed" prefix, which names the wrong phase:
        // nothing was replayed, the input was refused.
        engine::batch::BatchError::BatchFileUnusable(ref msg) => {
            ClientError::new(11, rsync_error!(11, "{}", msg).with_role(Role::Client))
        }
        other => {
            let msg = format!("batch replay failed: {other}");
            ClientError::new(1, rsync_error!(1, "{}", msg).with_role(Role::Client))
        }
    }
}

/// Builds the receiver `ServerConfig` that drives a `--read-batch` replay.
///
/// Reuses the daemon-pull receiver builder - on a pull the local client IS
/// the receiver, exactly the position a batch replay is in - then overrides
/// what a recorded batch dictates:
///
/// - no daemon connection is involved (upstream: main.c:1670 read_batch
///   forces `local_server = 1`), and
/// - every data-stream-affecting option takes its reconciled value: the
///   batch's bit where `check_batch_flags()` visits it, the invocation's
///   otherwise (`batch.c:121-162`), before `do_recv()` decodes the stream.
fn build_replay_server_config(
    config: &ClientConfig,
    dest_root: std::ffi::OsString,
    stream_flags: &engine::batch::BatchFlags,
    compat_flags: Option<protocol::CompatibilityFlags>,
) -> Result<crate::server::ServerConfig, ClientError> {
    // upstream: main.c:1548 send_filter_list(read_batch ? -1 : f_out) - the
    // replay parses the local filter rules without a peer to send them to.
    let filter_rules =
        remote::flags::build_wire_format_rules(config.filter_rules(), config.delete_excluded())?;
    let mut server_config = remote::daemon_transfer::build_server_config_for_receiver(
        config,
        &[dest_root],
        filter_rules,
    )?;
    server_config.connection.is_daemon_connection = false;

    // upstream: main.c:674-676 - read_batch calls set_allow_inc_recurse() on the
    // invocation's own options, before compat.c:647 check_batch_flags() forces
    // them to the batch's, so evaluate before the stream-flag overrides below.
    if let Some(flags) = compat_flags {
        crate::server::setup::refuse_incompatible_inc_recurse(
            config.allow_inc_recurse(false),
            flags,
            true,
        )
        .map_err(|e| {
            // upstream: compat.c:805-811 - the bare line, then
            // exit_cleanup(RERR_SYNTAX) as the not yet forked receiver.
            cause_line_error(
                e.to_string(),
                crate::exit_code::ExitCode::Syntax,
                Role::PreForkReceiver,
            )
        })?;
    }

    // A custom `--out-format` makes the replay receiver buffer one
    // metadata-bearing itemize event per transferred row (it suppresses its own
    // stdout); `handle_batch_read` drains and renders these, mirroring the
    // daemon/SSH pull drivers. Plain `-v`/`-i` keep printing their own default
    // output because `render_out_format_locally()` is false for them.
    server_config.flags.info_flags.out_format_active = config.render_out_format_locally();

    // upstream: batch.c:121-162 - the reconciled options the stream decodes
    // under.
    server_config.flags.recursive = stream_flags.recurse;
    server_config.flags.owner = stream_flags.preserve_uid;
    server_config.flags.group = stream_flags.preserve_gid;
    server_config.flags.links = stream_flags.preserve_links;
    server_config.flags.devices = stream_flags.preserve_devices;
    server_config.flags.hard_links = stream_flags.preserve_hard_links;
    server_config.flags.checksum = stream_flags.always_checksum;
    server_config.flags.dirs = stream_flags.xfer_dirs;
    server_config.flags.acls = stream_flags.preserve_acls;
    server_config.flags.xattrs = stream_flags.preserve_xattrs;
    server_config.write.inplace = stream_flags.inplace;
    // upstream: batch.c:158-161 - either bit makes append_mode positive;
    // --append-verify is append_mode 2.
    server_config.flags.append = stream_flags.append || stream_flags.append_verify;
    server_config.flags.append_verify = stream_flags.append_verify;
    // upstream: compat.c:419 getenv_nstr() pins a batch to zlib, which is
    // exactly the compact `-z` codec path; explicit choices do not apply.
    server_config.flags.compress = stream_flags.do_compression;
    server_config.connection.compress_choice = None;
    if server_config.flags.compress && server_config.connection.compression_level.is_none() {
        // upstream: options.c:3308-3311 - compress_level defaults to 6.
        server_config.connection.compression_level =
            Some(compress::zlib::CompressionLevel::Default);
    }
    Ok(server_config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::DirMergeOptions;
    use engine::batch::BatchMode;
    use std::cell::RefCell;
    use std::io::Read;
    use std::path::PathBuf;
    use std::rc::Rc;

    type BodyTap = Box<dyn FnOnce(Box<dyn Read>) -> Box<dyn Read>>;
    type OnTemp = Box<dyn FnOnce(&Path) -> std::io::Result<()>>;

    thread_local! {
        /// Wraps the next replay's batch body, so a test can act while the
        /// production replay is mid-file.
        static BODY_TAP: RefCell<Option<BodyTap>> = const { RefCell::new(None) };
    }

    /// Hands the replay's batch body to the installed tap, if any.
    pub(super) fn tap_replay_body<R: Read + 'static>(body: R) -> Box<dyn Read> {
        let body: Box<dyn Read> = Box::new(body);
        match BODY_TAP.with(|tap| tap.borrow_mut().take()) {
            Some(tap) => tap(body),
            None => body,
        }
    }

    /// The replay's in-progress temp (`.name.XXXXXX`) directly under `dest`.
    fn replay_temp_in(dest: &Path) -> Option<PathBuf> {
        std::fs::read_dir(dest).ok()?.flatten().find_map(|entry| {
            let name = entry.file_name();
            (name.as_encoded_bytes().first() == Some(&b'.')).then(|| entry.path())
        })
    }

    /// Runs `on_temp` once, on the first batch read after the replay opened
    /// its temp in `dest`; the read itself then proceeds, or fails with the
    /// error `on_temp` returns.
    struct OnReplayTemp {
        inner: Box<dyn Read>,
        dest: PathBuf,
        on_temp: Option<OnTemp>,
    }

    impl Read for OnReplayTemp {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.on_temp.is_some()
                && let Some(temp) = replay_temp_in(&self.dest)
                && let Some(on_temp) = self.on_temp.take()
            {
                on_temp(&temp)?;
            }
            self.inner.read(buf)
        }
    }

    /// Installs `on_temp` for the next replay into `dest`.
    fn on_replay_temp(dest: &Path, on_temp: impl FnOnce(&Path) -> std::io::Result<()> + 'static) {
        let dest = dest.to_path_buf();
        BODY_TAP.with(|tap| {
            *tap.borrow_mut() = Some(Box::new(move |inner| {
                Box::new(OnReplayTemp {
                    inner,
                    dest,
                    on_temp: Some(Box::new(on_temp)),
                })
            }));
        });
    }

    /// A recorded batch for one 4 MiB file `big`, large enough that the replay
    /// keeps reading the batch after it opened the file's temp.
    fn big_file_batch(root: &Path) -> PathBuf {
        let source = root.join("src");
        std::fs::create_dir_all(&source).unwrap();
        let payload: Vec<u8> = (0..4u32 << 20).map(|i| (i % 251) as u8).collect();
        std::fs::write(source.join("big"), payload).unwrap();
        let batch_path = root.join("big.batch");
        record_recurse_batch(&source, &batch_path, &root.join("write_dest"));
        batch_path
    }

    /// Replays `batch_path` into `dest` the way `--read-batch` does.
    fn replay_into(batch_path: &Path, dest: &Path) -> Result<ClientSummary, ClientError> {
        let batch_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let config = ClientConfig::builder()
            .compress(false)
            .transfer_args([dest.to_string_lossy().to_string()])
            .build();
        handle_batch_read(&batch_cfg, &config).expect("read mode handled")
    }

    /// The second-signal abort removes the temp a running replay is writing.
    ///
    /// WHY: the abort runs the exit cleanup and then exits; a temp it does not
    /// remove is left behind for good, since the guard that would unlink it
    /// never runs. The check is made right after the abort, before the
    /// replay's own guard could hide a missed sweep.
    ///
    /// upstream: receiver.c:1392-1395 cleanup_set() records the temp;
    /// cleanup.c:219-220 _exit_cleanup() unlinks it.
    #[test]
    fn a_second_signal_abort_removes_the_replay_temp() {
        let _registry = test_support::cleanup_registry_test_guard();
        engine::CleanupManager::global().reset_for_testing();
        let temp = test_support::create_tempdir();
        let batch_path = big_file_batch(temp.path());
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let swept = Rc::new(RefCell::new(None));
        let swept_in_tap = Rc::clone(&swept);

        on_replay_temp(&dest, move |replay_temp| {
            let code = crate::exit_code::abort(&crate::exit_code::ExitCodeLatch::new(), 20);
            *swept_in_tap.borrow_mut() = Some((code, replay_temp.exists()));
            Err(std::io::Error::other("stopped after the abort"))
        });
        let _ = replay_into(&batch_path, &dest);

        let (code, temp_left) = swept.borrow_mut().take().expect("the replay opened a temp");
        assert_eq!(code, Some(20));
        assert!(!temp_left, "the abort must unlink the replay temp");
        engine::CleanupManager::global().reset_for_testing();
    }

    /// The abort unlinks the replay temp through the directory the replay
    /// opened it in. If that directory is renamed and a symlink to another
    /// directory put in its place, a same-named file there survives.
    ///
    /// WHY: a path-based unlink re-resolves the destination name at abort
    /// time, so a swapped-in symlink would delete a file outside the transfer.
    ///
    /// upstream: cleanup.c:219-220 do_unlink_at(cleanup_fname);
    /// syscall.c:1250-1280 do_unlink_at() resolves the parent without
    /// following a swapped-in symlink.
    #[cfg(unix)]
    #[test]
    fn the_replay_temp_abort_unlink_does_not_follow_a_swapped_parent() {
        let _registry = test_support::cleanup_registry_test_guard();
        engine::CleanupManager::global().reset_for_testing();
        let temp = test_support::create_tempdir();
        let batch_path = big_file_batch(temp.path());
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let moved = temp.path().join("dest.moved");
        let victim_dir = temp.path().join("victim");
        let seen = Rc::new(RefCell::new(None));
        let seen_in_tap = Rc::clone(&seen);
        let (tap_dest, tap_moved, tap_victim) = (dest.clone(), moved, victim_dir);

        on_replay_temp(&dest, move |replay_temp| {
            let name = replay_temp.file_name().unwrap().to_owned();
            std::fs::rename(&tap_dest, &tap_moved)?;
            std::fs::create_dir(&tap_victim)?;
            std::fs::write(tap_victim.join(&name), b"victim")?;
            std::os::unix::fs::symlink(&tap_victim, &tap_dest)?;

            crate::exit_code::abort(&crate::exit_code::ExitCodeLatch::new(), 20);
            *seen_in_tap.borrow_mut() = Some((
                tap_victim.join(&name).exists(),
                tap_moved.join(&name).exists(),
            ));
            Err(std::io::Error::other("stopped after the abort"))
        });
        let _ = replay_into(&batch_path, &dest);

        let (victim_kept, real_temp_left) =
            seen.borrow_mut().take().expect("the replay opened a temp");
        assert!(
            victim_kept,
            "the abort must not unlink through the swapped symlink"
        );
        assert!(!real_temp_left, "the abort must unlink the real temp");
        engine::CleanupManager::global().reset_for_testing();
    }

    /// Once the abort sweep has run, the replay opens no new temp and stops
    /// as the signal it is: a temp opened after the sweep would have nobody
    /// left to remove it.
    ///
    /// upstream: cleanup.c:119 - `_exit_cleanup()` does not return, so
    /// receiver.c:1392 never opens another temp after it.
    #[test]
    fn a_replay_after_the_abort_sweep_opens_no_temp() {
        let _registry = test_support::cleanup_registry_test_guard();
        engine::CleanupManager::global().reset_for_testing();
        let temp = test_support::create_tempdir();
        let batch_path = big_file_batch(temp.path());
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        engine::CleanupManager::global().finalize_partials();
        let result = replay_into(&batch_path, &dest);
        engine::CleanupManager::global().reset_for_testing();

        let error = result.expect_err("the swept replay must stop");
        assert_eq!(error.exit_code(), 20);
        assert_eq!(replay_temp_in(&dest), None, "no temp may be opened");
        assert!(!dest.join("big").exists());
    }

    /// The first shutdown signal stops a `--read-batch` replay with exit 20,
    /// leaving neither the file nor its temp.
    ///
    /// WHY: a client replaying a batch is neither a server nor a receiver
    /// process, so upstream exits on the first signal; the replay has no
    /// socket for the signal watcher to close, so without its own check it
    /// would run to the end and exit 0.
    ///
    /// upstream: rsync.c:921-927 sig_int() - exit_cleanup(RERR_SIGNAL) when
    /// !am_server && !am_receiver.
    #[test]
    fn the_first_signal_stops_a_replay_with_exit_20() {
        let _registry = test_support::cleanup_registry_test_guard();
        engine::CleanupManager::global().reset_for_testing();
        let temp = test_support::create_tempdir();
        let batch_path = big_file_batch(temp.path());
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        on_replay_temp(&dest, |_| {
            fast_io::signal::mark_shutdown();
            Ok(())
        });
        let result = replay_into(&batch_path, &dest);
        fast_io::signal::reset_shutdown_for_testing();

        let error = result.expect_err("the signal must stop the replay");
        assert_eq!(error.exit_code(), 20);
        assert!(!dest.join("big").exists(), "the file must not be committed");
        assert_eq!(replay_temp_in(&dest), None, "no temp may be left");
    }

    fn read_batch_config(proto: i32) -> BatchConfig {
        BatchConfig::new(BatchMode::Read, "test_batch".to_owned(), proto)
    }

    fn config_with_compress(compress: bool) -> ClientConfig {
        ClientConfig::builder().compress(compress).build()
    }

    /// A protocol violation inside the recorded stream ends a replay exactly
    /// as it ends a live receive: RERR_PROTOCOL (2) and the receiver's own
    /// text, not the generic exit-1 replay failure.
    #[test]
    fn replay_protocol_violation_exits_rerr_protocol_with_the_bare_text() {
        let err = map_replay_error(protocol::protocol_violation(
            "Invalid block index 100 (count=3) [receiver]",
        ));
        assert_eq!(err.exit_code(), 2);
        let rendered = err.to_string();
        assert!(
            rendered.contains("Invalid block index 100 (count=3) [receiver]")
                && !rendered.contains("batch replay failed"),
            "{rendered}"
        );
    }
    /// Non-vacuity companion: an ordinary replay I/O failure keeps exit 1.
    #[test]
    fn replay_io_failure_keeps_the_generic_exit_code() {
        let err = map_replay_error(std::io::Error::other("disk full"));
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("batch replay failed: disk full"));
    }
    /// A destination get_local_name() refuses ends a replay as it ends a pull:
    /// upstream's line and code, not the generic exit-1 replay failure.
    ///
    /// upstream: main.c:835-846 and :871-875
    #[test]
    fn replay_reports_a_refused_destination_as_the_receiver_does() {
        let err = map_replay_error(DestinationConflict::DirectoryOverNonDirectory.into());
        assert_eq!(err.exit_code(), 3);
        assert_eq!(
            err.cause_line(),
            Some("ERROR: cannot overwrite non-directory with a directory")
        );
    }
    #[test]
    fn read_batch_rejects_remote_destination() {
        let batch_cfg = read_batch_config(30);
        let config = ClientConfig::builder()
            .compress(false)
            .transfer_args(["rsync://host/mod/dest"])
            .build();
        let result = handle_batch_read(&batch_cfg, &config);
        assert!(result.is_some());
        assert!(result.unwrap().is_err());
    }

    /// A `--read-batch` file recorded with a protocol newer than this build
    /// supports must abort with `RERR_PROTOCOL` (exit 2), not the generic
    /// exit 1 replay-failure code.
    ///
    /// WHY: upstream compat.c:615-618 setup_protocol() prints "The protocol
    /// version in the batch file is too new (%d > %d)." and calls
    /// exit_cleanup(RERR_PROTOCOL). The reader tags this case as a
    /// `protocol::ProtocolViolation`; if the dispatch map_err collapsed it to
    /// exit 1 a caller would mistake a fundamental protocol incompatibility for
    /// a mere usage error. This pins the RERR_PROTOCOL mapping and the bare
    /// upstream diagnostic text.
    #[test]
    fn read_batch_from_newer_protocol_exits_rerr_protocol() {
        let temp = test_support::create_tempdir();
        let batch_path = temp.path().join("too_new.batch");
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        // Record a header stamped with protocol 34, one past the supported max.
        let write_cfg = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().into_owned(),
            34,
        );
        let mut writer = BatchWriter::new(write_cfg).unwrap();
        writer
            .write_header(engine::batch::BatchFlags::default())
            .unwrap();
        writer.finalize().unwrap();

        let read_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let config = ClientConfig::builder()
            .compress(false)
            .transfer_args([dest.to_string_lossy().to_string()])
            .build();

        let err = handle_batch_read(&read_cfg, &config)
            .expect("read mode handled")
            .expect_err("too-new batch must be rejected");
        assert_eq!(
            err.exit_code(),
            2,
            "too-new batch must exit RERR_PROTOCOL (2), got {}",
            err.exit_code()
        );
        assert!(
            err.to_string().contains("too new"),
            "expected upstream 'too new' diagnostic, got: {err}"
        );
    }

    /// Writes a header-only protocol-32 batch whose compat flags carry
    /// CF_INC_RECURSE.
    fn inc_recurse_batch(dir: &std::path::Path) -> BatchConfig {
        let path = dir.join("inc_recurse.batch").to_string_lossy().into_owned();
        let compat = protocol::CompatibilityFlags::INC_RECURSE
            | protocol::CompatibilityFlags::VARINT_FLIST_FLAGS;
        let write_cfg = BatchConfig::new(BatchMode::Write, path.clone(), 32)
            .with_compat_flags(compat.bits() as i32)
            .with_checksum_seed(1);
        let mut writer = BatchWriter::new(write_cfg).unwrap();
        writer
            .write_header(engine::batch::BatchFlags {
                recurse: true,
                ..Default::default()
            })
            .unwrap();
        writer.finalize().unwrap();
        BatchConfig::new(BatchMode::Read, path, 32)
    }

    /// upstream main.c:674-676 + compat.c:805-810: --read-batch evaluates
    /// set_allow_inc_recurse() on the invocation's own options, so replaying an
    /// inc-recursive batch with options that need the whole list (or without
    /// -r, which the batch's recurse bit does not rescue) aborts RERR_SYNTAX
    /// instead of mis-replaying the stream. So does --no-inc-recursive
    /// (options.c:665), which that function never sets back to 1.
    #[test]
    fn read_batch_refuses_inc_recurse_its_options_disallow() {
        let temp = test_support::create_tempdir();
        let read_cfg = inc_recurse_batch(temp.path());
        let dest = temp.path().join("dest").to_string_lossy().into_owned();
        for (name, config) in [
            (
                "--delete-after",
                ClientConfig::builder()
                    .recursive(true)
                    .delete_after(true)
                    .transfer_args([dest.clone()])
                    .build(),
            ),
            (
                "no -r",
                ClientConfig::builder()
                    .recursive(false)
                    .transfer_args([dest.clone()])
                    .build(),
            ),
            (
                "--no-inc-recursive",
                ClientConfig::builder()
                    .recursive(true)
                    .inc_recursive_send(false)
                    .transfer_args([dest.clone()])
                    .build(),
            ),
        ] {
            let err = handle_batch_read(&read_cfg, &config)
                .expect("read mode handled")
                .expect_err(name);
            assert_eq!(err.exit_code(), 1, "{name}: RERR_SYNTAX");
            assert_eq!(
                err.cause_line(),
                Some("Incompatible options specified for inc-recursive batch file."),
                "{name}: {err}"
            );
            assert!(err.to_string().contains("[Receiver="), "{name}: {err}");
        }

        // Opposed control: plain -r with --delete is allowed, so whatever the
        // header-only replay does next, it is not this refusal.
        let config = ClientConfig::builder()
            .recursive(true)
            .delete(true)
            .transfer_args([dest])
            .build();
        if let Err(err) = handle_batch_read(&read_cfg, &config).expect("read mode handled") {
            assert!(
                !err.cause_line()
                    .is_some_and(|line| line.contains("Incompatible options")),
                "{err}"
            );
        }
    }

    /// Control: an in-range batch (protocol 32) round-trips through the same
    /// `handle_batch_read` dispatch and succeeds. This anchors the too-new
    /// rejection above - the RERR_PROTOCOL gate must fire ONLY when the
    /// recorded protocol exceeds the supported maximum, never for a batch this
    /// build can actually replay.
    #[test]
    fn read_batch_in_range_protocol_replays_successfully() {
        use engine::local_copy::{LocalCopyExecution, LocalCopyOptions, LocalCopyPlan};
        use protocol::CompatibilityFlags;

        let temp = test_support::create_tempdir();
        let source = temp.path().join("src");
        let batch_path = temp.path().join("in_range.batch");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("hello.txt"), b"in-range batch payload").unwrap();

        // Record a valid protocol-32 batch via the --only-write-batch path,
        // mirroring the production compat flags the CLI assembles.
        let compat = CompatibilityFlags::SAFE_FILE_LIST
            | CompatibilityFlags::AVOID_XATTR_OPTIMIZATION
            | CompatibilityFlags::CHECKSUM_SEED_FIX
            | CompatibilityFlags::INPLACE_PARTIAL_DIR
            | CompatibilityFlags::VARINT_FLIST_FLAGS;
        let write_cfg = BatchConfig::new(
            BatchMode::OnlyWrite,
            batch_path.to_string_lossy().into_owned(),
            32,
        )
        .with_compat_flags(compat.bits() as i32)
        .with_checksum_seed(1);
        let writer = Arc::new(Mutex::new(BatchWriter::new(write_cfg).unwrap()));
        writer
            .lock()
            .unwrap()
            .write_header(engine::batch::BatchFlags {
                recurse: true,
                ..Default::default()
            })
            .unwrap();

        let options = LocalCopyOptions::default()
            .recursive(true)
            .batch_writer(Some(Arc::clone(&writer)));
        let mut src_os = source.into_os_string();
        src_os.push("/");
        let operands = vec![src_os, temp.path().join("write_dest").into_os_string()];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        plan.execute_with_options(LocalCopyExecution::DryRun, options)
            .unwrap();
        {
            // Mirror finalize_batch's trailer: the five varlong30 stats
            // (upstream main.c:396-405) plus the goodbye NDX_DONE that
            // read_final_goodbye() consumes - the real receiver reads both.
            let mut w = writer.lock().unwrap();
            w.write_stats(&BatchStats {
                total_read: 0,
                total_written: 0,
                total_size: 22,
                flist_buildtime: Some(0),
                flist_xfertime: Some(0),
            })
            .unwrap();
            w.write_data(&[0x00]).unwrap();
        }
        Arc::try_unwrap(writer)
            .expect("writer uniquely owned")
            .into_inner()
            .unwrap()
            .finalize()
            .unwrap();

        // Replay through the production dispatch entry point.
        let replay_dest = temp.path().join("replay");
        std::fs::create_dir_all(&replay_dest).unwrap();
        let read_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let config = ClientConfig::builder()
            .compress(false)
            .transfer_args([replay_dest.to_string_lossy().to_string()])
            .build();
        handle_batch_read(&read_cfg, &config)
            .expect("read mode handled")
            .expect("in-range batch must replay successfully");
        assert_eq!(
            std::fs::read(replay_dest.join("hello.txt")).unwrap(),
            b"in-range batch payload",
            "in-range replay must materialise the source file"
        );
    }

    /// An `--iconv` mismatch between the batch header and the replay
    /// invocation must abort with RERR_SYNTAX (exit 1), printing upstream's
    /// bare reconcile message.
    ///
    /// WHY: upstream batch.c:137-142 - every other stream-flag mismatch is
    /// forced to the batch's value, but iconv changes the byte encoding of
    /// the recorded names themselves, so `check_batch_flags()` calls
    /// `exit_cleanup(RERR_SYNTAX)`. The dispatch (compat.c:647-648 runs the
    /// check inside setup_protocol under read_batch) now owns this call; a
    /// dispatch that skipped the reconcile would feed mis-encoded names to
    /// the receiver instead of failing loudly.
    #[test]
    fn read_batch_iconv_mismatch_exits_rerr_syntax() {
        let temp = test_support::create_tempdir();
        let batch_path = temp.path().join("iconv.batch");
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        let write_cfg = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let mut writer = BatchWriter::new(write_cfg).unwrap();
        writer
            .write_header(engine::batch::BatchFlags {
                iconv: true,
                ..Default::default()
            })
            .unwrap();
        writer.finalize().unwrap();

        let read_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let config = ClientConfig::builder()
            .compress(false)
            .transfer_args([dest.to_string_lossy().to_string()])
            .build();

        let err = handle_batch_read(&read_cfg, &config)
            .expect("read mode handled")
            .expect_err("an --iconv mismatch must be fatal");
        assert_eq!(
            err.exit_code(),
            1,
            "iconv mismatch must exit RERR_SYNTAX (1), got {}",
            err.exit_code()
        );
        assert!(
            err.to_string().contains("--iconv"),
            "expected upstream's bare --iconv reconcile message, got: {err}"
        );
    }

    /// The replay summary reflects the REAL receiver's accounting: only the
    /// regular files the recorded stream transferred count as copied, never
    /// every flist entry.
    ///
    /// WHY: upstream counts `stats.xferred_files` per recorded transfer row
    /// (receiver.c:1051) - directories and the root entry are itemize rows,
    /// not transfers. The native replay fork counted every flist entry as a
    /// transferred regular file; driving dispatch through the receiver
    /// pipeline is what fixes the breakdown, so this pins the dispatch route
    /// itself: re-routing to the native replay inflates the count and fails
    /// here.
    #[test]
    fn read_batch_summary_counts_only_transferred_files() {
        use engine::local_copy::{LocalCopyExecution, LocalCopyOptions, LocalCopyPlan};
        use protocol::CompatibilityFlags;

        let temp = test_support::create_tempdir();
        let source = temp.path().join("src");
        let batch_path = temp.path().join("counts.batch");
        std::fs::create_dir_all(source.join("sub")).unwrap();
        std::fs::write(source.join("top.txt"), b"top payload").unwrap();
        std::fs::write(source.join("sub").join("inner.txt"), b"inner payload").unwrap();

        let compat = CompatibilityFlags::SAFE_FILE_LIST
            | CompatibilityFlags::AVOID_XATTR_OPTIMIZATION
            | CompatibilityFlags::CHECKSUM_SEED_FIX
            | CompatibilityFlags::INPLACE_PARTIAL_DIR
            | CompatibilityFlags::VARINT_FLIST_FLAGS;
        let write_cfg = BatchConfig::new(
            BatchMode::OnlyWrite,
            batch_path.to_string_lossy().into_owned(),
            32,
        )
        .with_compat_flags(compat.bits() as i32)
        .with_checksum_seed(1);
        let writer = Arc::new(Mutex::new(BatchWriter::new(write_cfg).unwrap()));
        writer
            .lock()
            .unwrap()
            .write_header(engine::batch::BatchFlags {
                recurse: true,
                ..Default::default()
            })
            .unwrap();

        let options = LocalCopyOptions::default()
            .recursive(true)
            .batch_writer(Some(Arc::clone(&writer)));
        let mut src_os = source.into_os_string();
        src_os.push("/");
        let operands = vec![src_os, temp.path().join("write_dest").into_os_string()];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        plan.execute_with_options(LocalCopyExecution::DryRun, options)
            .unwrap();
        {
            let mut w = writer.lock().unwrap();
            w.write_stats(&BatchStats {
                total_read: 0,
                total_written: 0,
                total_size: 24,
                flist_buildtime: Some(0),
                flist_xfertime: Some(0),
            })
            .unwrap();
            w.write_data(&[0x00]).unwrap();
        }
        Arc::try_unwrap(writer)
            .expect("writer uniquely owned")
            .into_inner()
            .unwrap()
            .finalize()
            .unwrap();

        let replay_dest = temp.path().join("replay");
        std::fs::create_dir_all(&replay_dest).unwrap();
        let read_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let config = ClientConfig::builder()
            .compress(false)
            .transfer_args([replay_dest.to_string_lossy().to_string()])
            .build();
        let summary = handle_batch_read(&read_cfg, &config)
            .expect("read mode handled")
            .expect("batch must replay successfully");

        assert_eq!(
            std::fs::read(replay_dest.join("top.txt")).unwrap(),
            b"top payload"
        );
        assert_eq!(
            std::fs::read(replay_dest.join("sub").join("inner.txt")).unwrap(),
            b"inner payload"
        );
        // Flist carries ".", "sub", "top.txt", "sub/inner.txt" - only the two
        // regular files are recorded transfers (receiver.c:1051).
        assert_eq!(
            summary.files_copied(),
            2,
            "only the recorded transfers count as copied, not every flist entry"
        );
    }

    /// Records a recursive protocol-32 batch for `source` into `batch_path`
    /// via the `--only-write-batch` local-copy path, then appends the stats
    /// trailer + goodbye the real replay receiver reads. Shared by the replay
    /// parity tests below so each varies only the replay-side config.
    fn record_recurse_batch(
        source: &std::path::Path,
        batch_path: &std::path::Path,
        dest: &std::path::Path,
    ) {
        use engine::local_copy::{LocalCopyExecution, LocalCopyOptions, LocalCopyPlan};
        use protocol::CompatibilityFlags;

        let compat = CompatibilityFlags::SAFE_FILE_LIST
            | CompatibilityFlags::AVOID_XATTR_OPTIMIZATION
            | CompatibilityFlags::CHECKSUM_SEED_FIX
            | CompatibilityFlags::INPLACE_PARTIAL_DIR
            | CompatibilityFlags::VARINT_FLIST_FLAGS;
        let write_cfg = BatchConfig::new(
            BatchMode::OnlyWrite,
            batch_path.to_string_lossy().into_owned(),
            32,
        )
        .with_compat_flags(compat.bits() as i32)
        .with_checksum_seed(1);
        let writer = Arc::new(Mutex::new(BatchWriter::new(write_cfg).unwrap()));
        writer
            .lock()
            .unwrap()
            .write_header(engine::batch::BatchFlags {
                recurse: true,
                ..Default::default()
            })
            .unwrap();

        let options = LocalCopyOptions::default()
            .recursive(true)
            .batch_writer(Some(Arc::clone(&writer)));
        let mut src_os = source.to_path_buf().into_os_string();
        src_os.push("/");
        let operands = vec![src_os, dest.to_path_buf().into_os_string()];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        plan.execute_with_options(LocalCopyExecution::DryRun, options)
            .unwrap();
        {
            let mut w = writer.lock().unwrap();
            w.write_stats(&BatchStats {
                total_read: 0,
                total_written: 0,
                total_size: 0,
                flist_buildtime: Some(0),
                flist_xfertime: Some(0),
            })
            .unwrap();
            w.write_data(&[0x00]).unwrap();
        }
        Arc::try_unwrap(writer)
            .expect("writer uniquely owned")
            .into_inner()
            .unwrap()
            .finalize()
            .unwrap();
    }

    /// `--read-batch --delete` must run the real receiver's delete pass, so an
    /// extraneous destination file is removed and the summary counts it.
    ///
    /// WHY: upstream generator.c:3290-3291 `do_delete_pass()` runs regardless of
    /// read_batch (the replaying generator forks and runs locally, main.c:674-686).
    /// The reunified replay drive skipped every delete site, so `--delete` was a
    /// silent no-op. The paired control (no `--delete`) proves the stale file
    /// survives without the flag, so the deletion is attributable to `--delete`
    /// and not to the transfer itself.
    #[test]
    fn read_batch_delete_removes_extraneous_dest_file() {
        let temp = test_support::create_tempdir();
        let source = temp.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("keep.txt"), b"keep payload").unwrap();
        let batch_path = temp.path().join("delete.batch");
        record_recurse_batch(&source, &batch_path, &temp.path().join("write_dest"));

        // Control: replay WITHOUT --delete leaves the extraneous file in place.
        let ctrl_dest = temp.path().join("ctrl");
        std::fs::create_dir_all(&ctrl_dest).unwrap();
        std::fs::write(ctrl_dest.join("stale.txt"), b"stale").unwrap();
        let ctrl_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let ctrl_config = ClientConfig::builder()
            .compress(false)
            .transfer_args([ctrl_dest.to_string_lossy().to_string()])
            .build();
        let ctrl_summary = handle_batch_read(&ctrl_cfg, &ctrl_config)
            .expect("read mode handled")
            .expect("control batch must replay");
        assert!(
            ctrl_dest.join("stale.txt").exists(),
            "without --delete the extraneous file must survive"
        );
        assert_eq!(ctrl_summary.items_deleted(), 0, "control deletes nothing");

        // Treatment: replay WITH --delete removes the extraneous file.
        let del_dest = temp.path().join("del");
        std::fs::create_dir_all(&del_dest).unwrap();
        std::fs::write(del_dest.join("stale.txt"), b"stale").unwrap();
        let del_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let del_config = ClientConfig::builder()
            .compress(false)
            .delete(true)
            .transfer_args([del_dest.to_string_lossy().to_string()])
            .build();
        let del_summary = handle_batch_read(&del_cfg, &del_config)
            .expect("read mode handled")
            .expect("delete batch must replay");
        assert_eq!(
            std::fs::read(del_dest.join("keep.txt")).unwrap(),
            b"keep payload",
            "the transferred file must still land"
        );
        assert!(
            !del_dest.join("stale.txt").exists(),
            "--read-batch --delete must remove the extraneous file"
        );
        assert_eq!(
            del_summary.items_deleted(),
            1,
            "the delete pass must count the extraneous file"
        );
    }

    /// `--read-batch -b` must preserve the pre-image at the backup name, exactly
    /// as the network receiver's commit tier does.
    ///
    /// WHY: upstream generator.c:2762-2768 resolves `get_backup_name` under
    /// read_batch + make_backups; the network commit (sync.rs) renames the
    /// existing file to its backup before the temp file lands, but the reunified
    /// replay drive reimplemented the commit inline and omitted the backup step.
    /// The paired control (no `-b`) proves the pre-image is otherwise lost, so the
    /// preserved backup is attributable to `-b`.
    #[test]
    fn read_batch_backup_preserves_pre_image() {
        let temp = test_support::create_tempdir();
        let source = temp.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("top.txt"), b"new payload").unwrap();
        let batch_path = temp.path().join("backup.batch");
        record_recurse_batch(&source, &batch_path, &temp.path().join("write_dest"));

        // Control: replay WITHOUT -b overwrites the pre-image, leaving no backup.
        let ctrl_dest = temp.path().join("ctrl");
        std::fs::create_dir_all(&ctrl_dest).unwrap();
        std::fs::write(ctrl_dest.join("top.txt"), b"stale pre-image").unwrap();
        let ctrl_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let ctrl_config = ClientConfig::builder()
            .compress(false)
            .transfer_args([ctrl_dest.to_string_lossy().to_string()])
            .build();
        handle_batch_read(&ctrl_cfg, &ctrl_config)
            .expect("read mode handled")
            .expect("control batch must replay");
        assert_eq!(
            std::fs::read(ctrl_dest.join("top.txt")).unwrap(),
            b"new payload",
            "control overwrites the destination"
        );
        assert!(
            !ctrl_dest.join("top.txt~").exists(),
            "without -b there is no backup pre-image"
        );

        // Treatment: replay WITH -b keeps the pre-image at "top.txt~".
        let bak_dest = temp.path().join("bak");
        std::fs::create_dir_all(&bak_dest).unwrap();
        std::fs::write(bak_dest.join("top.txt"), b"stale pre-image").unwrap();
        let bak_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let bak_config = ClientConfig::builder()
            .compress(false)
            .backup(true)
            .transfer_args([bak_dest.to_string_lossy().to_string()])
            .build();
        handle_batch_read(&bak_cfg, &bak_config)
            .expect("read mode handled")
            .expect("backup batch must replay");
        assert_eq!(
            std::fs::read(bak_dest.join("top.txt")).unwrap(),
            b"new payload",
            "the destination is updated to the new payload"
        );
        assert_eq!(
            std::fs::read(bak_dest.join("top.txt~")).unwrap(),
            b"stale pre-image",
            "--read-batch -b must preserve the pre-image at the backup name"
        );
    }

    /// `--read-batch` with a custom `--out-format` must itemize each transferred
    /// row through the same owner the network receiver uses, so the CLI renders
    /// the template. The reunified replay drive force-cleared `out_format_active`
    /// and never itemized, so the rows were lost.
    ///
    /// WHY: upstream receiver.c:1424 `log_item(log_code, file, iflags, NULL)`
    /// runs per transferred row regardless of read_batch (generator.c:672's
    /// `!read_batch` guards only the wire itemize header, not the local log).
    /// The paired control (no out-format) proves no events surface without it,
    /// so the itemize rows are attributable to the out-format request.
    #[test]
    fn read_batch_out_format_itemizes_transferred_rows() {
        let temp = test_support::create_tempdir();
        let source = temp.path().join("src");
        std::fs::create_dir_all(source.join("sub")).unwrap();
        std::fs::write(source.join("top.txt"), b"top payload").unwrap();
        std::fs::write(source.join("sub").join("inner.txt"), b"inner payload").unwrap();
        let batch_path = temp.path().join("itemize.batch");
        record_recurse_batch(&source, &batch_path, &temp.path().join("write_dest"));

        // Control: replay WITHOUT a custom out-format buffers no itemize events.
        let ctrl_dest = temp.path().join("ctrl");
        std::fs::create_dir_all(&ctrl_dest).unwrap();
        let ctrl_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let ctrl_config = ClientConfig::builder()
            .compress(false)
            .transfer_args([ctrl_dest.to_string_lossy().to_string()])
            .build();
        let ctrl_summary = handle_batch_read(&ctrl_cfg, &ctrl_config)
            .expect("read mode handled")
            .expect("control batch must replay");
        assert!(
            ctrl_summary.events().is_empty(),
            "no custom out-format means no buffered itemize events"
        );

        // Treatment: a custom out-format collects one metadata event per
        // transferred regular file (the two files, never the dir/root rows).
        let fmt_dest = temp.path().join("fmt");
        std::fs::create_dir_all(&fmt_dest).unwrap();
        let fmt_cfg = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().into_owned(),
            32,
        );
        let fmt_config = ClientConfig::builder()
            .compress(false)
            .render_out_format_locally(true)
            .transfer_args([fmt_dest.to_string_lossy().to_string()])
            .build();
        let fmt_summary = handle_batch_read(&fmt_cfg, &fmt_config)
            .expect("read mode handled")
            .expect("out-format batch must replay");
        let names: Vec<String> = fmt_summary
            .events()
            .iter()
            .map(|e| e.relative_path().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n == "top.txt"),
            "itemize events must cover top.txt, got {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "sub/inner.txt"),
            "itemize events must cover sub/inner.txt, got {names:?}"
        );
        // Every transferred regular file itemizes as a received file (`>f...`),
        // exactly as the network receiver renders it; the row is driven by the
        // recorded stream, not the local plan.
        for name in ["top.txt", "sub/inner.txt"] {
            let event = fmt_summary
                .events()
                .iter()
                .find(|e| e.relative_path().to_string_lossy() == name)
                .expect("file event present");
            let itemize = event
                .itemize_override()
                .expect("a remote itemize event carries its rendered flags");
            assert!(
                itemize.starts_with(">f"),
                "{name} must itemize as a received regular file, got {itemize:?}"
            );
        }
    }

    /// upstream: batch.c:125-128 - a protocol-29 header has no `--inplace`
    /// bit for check_batch_flags() to visit, so the replay keeps the
    /// invocation's `--inplace`; at protocol 30+ the header's clear bit wins.
    /// The receiver config must carry the reconciled value, not the header's.
    #[test]
    fn replay_keeps_options_the_batch_protocol_does_not_record() {
        let config = ClientConfig::builder().inplace(true).build();
        let active = config_batch_flags(&config);
        let recorded = engine::batch::BatchFlags::default();
        for (protocol, inplace) in [(29, true), (30, false)] {
            let flags = reconcile_with_batch(recorded, active, protocol).unwrap();
            let server = build_replay_server_config(&config, "dest".into(), &flags, None).unwrap();
            assert_eq!(server.write.inplace, inplace, "protocol {protocol}");
        }
    }

    /// WHY: 3.5.2 records one stream-flag bit per append mode, so a batch
    /// written under `--append-verify` must carry only bit 14; setting bit 13
    /// too would make a 3.5.2 reader replay it as plain `--append`.
    /// upstream: batch.c:101-102, :158-161.
    #[test]
    fn write_batch_records_one_bit_per_append_mode() {
        let verify = config_batch_flags(&ClientConfig::builder().append_verify(true).build());
        assert!(verify.append_verify && !verify.append);
        // Protocol 29 checks the prefix but records the option as given
        // (main.c:2161 runs before compat.c:672-682).
        for protocol in [None, Some(protocol::ProtocolVersion::V29)] {
            let plain = config_batch_flags(
                &ClientConfig::builder()
                    .append(true)
                    .protocol_version(protocol)
                    .build(),
            );
            assert!(plain.append && !plain.append_verify, "{protocol:?}");
        }
    }

    /// WHY: either append bit makes 3.5.2's `append_mode` positive, so an
    /// `--append-verify` batch must replay with append on - otherwise the
    /// replay rebuilds only the recorded tail and drops the kept prefix.
    /// upstream: batch.c:158-161.
    #[test]
    fn replay_of_an_append_verify_batch_appends() {
        let config = ClientConfig::builder().build();
        let recorded = engine::batch::BatchFlags {
            inplace: true,
            append_verify: true,
            ..Default::default()
        };
        let server = build_replay_server_config(&config, "dest".into(), &recorded, None).unwrap();
        assert!(server.flags.append && server.flags.append_verify && server.write.inplace);
    }

    #[test]
    fn write_batch_skips_read_handling() {
        let batch_cfg = BatchConfig::new(BatchMode::Write, "test_batch".to_owned(), 30);
        let config = config_with_compress(false);
        assert!(handle_batch_read(&batch_cfg, &config).is_none());
    }

    /// Reads back the stream flags recorded by `write_batch_header`.
    fn recorded_flags(compress: bool, proto: i32) -> engine::batch::BatchFlags {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("test.batch");
        let batch_cfg =
            BatchConfig::new(BatchMode::Write, path.to_string_lossy().to_string(), proto)
                .with_checksum_seed(1);

        let config = config_with_compress(compress);
        let writer_arc = create_batch_writer(&batch_cfg, &config).unwrap();
        write_batch_header(&writer_arc, &config).unwrap();
        drop(writer_arc);

        let read_cfg = BatchConfig::new(BatchMode::Read, path.to_string_lossy().to_string(), proto);
        let mut reader = engine::batch::BatchReader::new(read_cfg).unwrap();
        reader.read_header().unwrap()
    }

    /// upstream: batch.c:68 `&do_compression` occupies stream-flag bit 8 and
    /// batch.c:96-113 `write_stream_flags()` sets it whenever the option is
    /// active. A batch recorded under `-z` therefore has to advertise the bit
    /// so `--read-batch` decodes the deflated tokens instead of plain ones.
    #[test]
    fn write_batch_header_sets_do_compression_under_compress() {
        assert!(recorded_flags(true, 31).do_compression);
    }

    /// upstream: batch.c:96-113 - a flag that is off contributes no bit, so a
    /// batch written without `-z` keeps bit 8 clear and its body stays in
    /// `token.c:simple_send_token()` framing.
    #[test]
    fn write_batch_header_leaves_do_compression_clear_without_compress() {
        assert!(!recorded_flags(false, 31).do_compression);
    }

    /// upstream: batch.c:124-125 - `flag_ptr[7]` is NULL below protocol 29, so
    /// bits 7 and 8 do not exist in a proto-28 batch even with `-z` active.
    #[test]
    fn write_batch_header_omits_do_compression_below_protocol_29() {
        assert!(!recorded_flags(true, 28).do_compression);
    }

    /// [`batch_filter_lines`] as text for comparison.
    fn listed(rules: &[FilterRuleSpec]) -> Vec<String> {
        batch_filter_lines(rules, false)
            .expect("rules must serialize")
            .into_iter()
            .map(|line| String::from_utf8(line).expect("ascii test rules"))
            .collect()
    }

    /// Each rule spells exactly as rsync 3.5.1 writes it into the `.sh`
    /// here-doc (recorded with `--write-batch` and the same `-f` rule).
    ///
    /// upstream: exclude.c:1844-1905 get_rule_prefix(for_xfer = 0) - P and R
    /// are excludes and includes carrying `r`, never literal `P`/`R`, and a
    /// side, perishable or xattr rule keeps its modifier. Writing `Pr` would
    /// make the replay's parser reject the rule (`r` after a side prefix).
    #[test]
    fn batch_filter_lines_match_upstream_get_rule_prefix() {
        let no_inherit = DirMergeOptions::new().inherit(false);
        let cases: [(FilterRuleSpec, &str); 10] = [
            (FilterRuleSpec::exclude("*.tmp"), "- *.tmp"),
            (FilterRuleSpec::include("*.rs"), "+ *.rs"),
            (FilterRuleSpec::protect("keep"), "-r keep"),
            (FilterRuleSpec::risk("junk"), "+r junk"),
            (FilterRuleSpec::hide("*.bak"), "-s *.bak"),
            (
                FilterRuleSpec::exclude("per").with_perishable(true),
                "-p per",
            ),
            (
                FilterRuleSpec::exclude("user.*").with_xattr_only(true),
                "-x user.*",
            ),
            (FilterRuleSpec::exclude("neg").with_negate(true), "-! neg"),
            (FilterRuleSpec::exclude("build/"), "- build/"),
            (FilterRuleSpec::dir_merge(".rules", no_inherit), ":n .rules"),
        ];
        for (rule, expected) in cases {
            assert_eq!(listed(&[rule]), vec![expected.to_owned()]);
        }
    }

    /// The here-doc lists upstream's `filter_list` at script time, not the
    /// upstream: exclude.c:1478-1481 parse_rule_tok() - under
    /// --delete-excluded the `.sh` lists `s` only on the rules given after the
    /// option, as 3.5.1 writes `- a` then `-s b` for
    /// `--exclude=a --delete-excluded --exclude=b`.
    #[test]
    fn batch_filter_lines_mark_only_rules_after_delete_excluded() {
        let mut before = FilterRuleSpec::exclude("a");
        before.mark_parsed_before_delete_excluded();
        let rules = [before, FilterRuleSpec::exclude("b")];
        let lines: Vec<Vec<u8>> = batch_filter_lines(&rules, true).expect("rules must serialize");
        assert_eq!(lines, [b"- a".to_vec(), b"-s b".to_vec()]);
    }

    /// option list: `-C` rules join only later, and a
    /// merge's `e` modifier is an exclude of the file ahead of the merge.
    ///
    /// upstream: exclude.c:1971-1987 and
    /// compat.c:863 (-C rules after the script), exclude.c:1558-1572 (`e`).
    #[test]
    fn batch_filter_lines_follow_upstream_filter_list() {
        assert!(listed(&[]).is_empty());
        assert_eq!(
            listed(&[
                FilterRuleSpec::exclude("RCS").with_cvs_origin(true),
                FilterRuleSpec::exclude("x"),
            ]),
            vec!["- x".to_owned()]
        );
        let exclude_self = DirMergeOptions::new().exclude_filter_file(true);
        assert_eq!(
            listed(&[FilterRuleSpec::dir_merge(".m", exclude_self)]),
            vec!["- .m".to_owned(), ": .m".to_owned()]
        );
    }

    /// Full round-trip: serialize rules, embed in batch script, verify output.
    #[test]
    fn serialize_and_embed_in_batch_script() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("roundtrip.batch");
        let batch_cfg = BatchConfig::new(BatchMode::Write, path.to_string_lossy().to_string(), 31)
            .with_checksum_seed(1);

        let rules = [
            FilterRuleSpec::exclude("*.tmp"),
            FilterRuleSpec::include("*/"),
            FilterRuleSpec::include("*.txt"),
            FilterRuleSpec::exclude("*"),
        ];
        let filter_text: Vec<u8> = batch_filter_lines(&rules, false)
            .expect("rules must serialize")
            .into_iter()
            .flat_map(|mut line| {
                line.push(b'\n');
                line
            })
            .collect();

        let result = engine::batch::script::generate_script_with_filters(
            &batch_cfg,
            Some(filter_text.as_slice()),
            None,
        );
        assert!(result.is_ok());

        let script_path = batch_cfg.script_file_path();
        let content = std::fs::read_to_string(&script_path).unwrap();
        assert!(
            content.contains("--filter='._-'"),
            "Script must include --filter='._-' for protocol >= 29: {content}"
        );
        assert!(content.contains("<<'#E#'"));
        assert!(content.contains("- *.tmp\n+ */\n+ *.txt\n- *\n"));
        assert!(content.contains("#E#"));
        assert!(content.contains("--read-batch="));
    }

    /// The header write produces the `.sh`, filter here-doc included, before
    /// any transfer data: upstream writes the script in setup_protocol()
    /// (compat.c:863-864), so it exists even when the run fails later.
    #[test]
    fn write_batch_header_writes_the_script_with_filter_rules() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("setup.batch");
        let batch_cfg = BatchConfig::new(BatchMode::Write, path.to_string_lossy().to_string(), 31)
            .with_checksum_seed(1);
        let config = ClientConfig::builder()
            .compress(false)
            .add_filter_rule(FilterRuleSpec::exclude("*.log"))
            .add_filter_rule(FilterRuleSpec::include("*.txt"))
            .batch_config(Some(batch_cfg.clone()))
            .build();

        let writer_arc = create_batch_writer(&batch_cfg, &config).unwrap();
        let script_path = batch_cfg.script_file_path();
        assert_eq!(
            std::fs::read(&script_path).unwrap(),
            b"",
            "the .sh exists, empty, from the moment the writer opens"
        );
        write_batch_header(&writer_arc, &config).unwrap();

        let content = std::fs::read_to_string(&script_path).unwrap();
        assert!(content.contains("--filter='._-'"), "{content}");
        assert!(
            content.ends_with("<<'#E#'\n- *.log\n+ *.txt\n#E#\n"),
            "{content}"
        );
    }

    /// A filter pattern carrying a newline aborts `--write-batch` with
    /// upstream's RERR_SYNTAX refusal at the point upstream refuses it: the
    /// `.sh` already holds the command, the here-doc opener and the rules
    /// before the bad one, and the batch file holds only its stream flags.
    ///
    /// Each rule is one line of the `<<'#E#'` here-doc, so a pattern such as
    /// `"x\n#E#\ntouch PWNED"` - reachable from a dir-merge or `--exclude-from`
    /// file in an untrusted tree - would end the here-doc early and append a
    /// shell command; the refusal keeps it out of the script entirely.
    ///
    /// upstream: batch.c:217-229 write_filter_rules(), main.c:2161.
    #[test]
    fn write_batch_header_refuses_newline_rule_like_upstream() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("inject.batch");
        let batch_cfg = BatchConfig::new(BatchMode::Write, path.to_string_lossy().to_string(), 31)
            .with_checksum_seed(1);
        let config = ClientConfig::builder()
            .compress(false)
            .add_filter_rule(FilterRuleSpec::exclude("*.log"))
            .add_filter_rule(FilterRuleSpec::exclude("x\n#E#\ntouch PWNED"))
            .batch_config(Some(batch_cfg.clone()))
            .build();

        let writer_arc = create_batch_writer(&batch_cfg, &config).unwrap();
        let err = write_batch_header(&writer_arc, &config)
            .expect_err("a newline-bearing filter pattern must be refused");
        drop(writer_arc);

        assert_eq!(err.exit_code(), 1, "upstream exits RERR_SYNTAX (1)");
        let rendered = err.message().to_string();
        assert!(
            rendered.contains(
                "cannot write a filter rule containing a newline to the batch replay script"
            ),
            "refusal must carry upstream's text: {rendered}"
        );
        let script = std::fs::read(batch_cfg.script_file_path()).unwrap();
        assert!(
            script.ends_with(b" ${1:-.} <<'#E#'\n- *.log\n"),
            "partial script must stop before the refused rule: {:?}",
            String::from_utf8_lossy(&script)
        );
        assert_eq!(
            std::fs::read(&path).unwrap().len(),
            4,
            "only the stream flags"
        );
    }

    /// upstream: batch.c:256-259 vs 269-272 - the `.sh` is opened first and
    /// its failure is RERR_FILESELECT (3); the batch file's own open failure
    /// is RERR_FILEIO (11). Both print "Batch file ... open error".
    #[test]
    fn create_batch_writer_open_failures_exit_like_upstream() {
        let temp = test_support::create_tempdir();
        let config = config_with_compress(false);

        let missing = temp.path().join("nodir").join("bf");
        let cfg = BatchConfig::new(BatchMode::Write, missing.to_string_lossy().to_string(), 31);
        let err = create_batch_writer(&cfg, &config).expect_err("no parent for the .sh");
        assert_eq!(err.exit_code(), 3, "{err}");
        assert!(err.to_string().contains("bf.sh\" open error"), "{err}");

        // The .sh opens, the batch file cannot: a directory sits at its path.
        let dir = temp.path().join("isdir");
        std::fs::create_dir(&dir).unwrap();
        let cfg = BatchConfig::new(BatchMode::Write, dir.to_string_lossy().to_string(), 31);
        let err = create_batch_writer(&cfg, &config).expect_err("batch path is a directory");
        assert_eq!(err.exit_code(), 11, "{err}");
        assert!(err.to_string().contains("isdir\" open error"), "{err}");
    }

    /// Without filter rules the script carries neither `--filter` nor a
    /// here-doc.
    #[test]
    fn write_batch_header_without_filters_writes_a_clean_script() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("nofilt.batch");
        let batch_cfg = BatchConfig::new(BatchMode::Write, path.to_string_lossy().to_string(), 31)
            .with_checksum_seed(1);
        let config = config_with_compress(false);
        let writer_arc = create_batch_writer(&batch_cfg, &config).unwrap();
        write_batch_header(&writer_arc, &config).unwrap();

        let summary = ClientSummary::from_summary(engine::local_copy::LocalCopySummary::default());
        finalize_batch(&writer_arc, &batch_cfg, &summary, true).unwrap();

        let content = std::fs::read_to_string(batch_cfg.script_file_path()).unwrap();
        assert!(
            !content.contains("--filter"),
            "No --filter without rules: {content}"
        );
        assert!(
            !content.contains("#E#"),
            "No heredoc without rules: {content}"
        );
    }
}
