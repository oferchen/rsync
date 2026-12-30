#![deny(unsafe_code)]

use super::operands::{ensure_transfer_operands_present, refuse_operand_count};
use super::preflight::{
    maybe_print_help_or_version, refuse_unsafe_munge_links, resolve_bind_address,
    resolve_desired_protocol, resolve_timeout, validate_feature_support,
    validate_stdin_sources_conflict,
};
use crate::frontend::execution::drive::messages::{
    fail_with_message, fail_with_option_error, fail_with_setup_error,
};
use crate::frontend::execution::drive::metadata::MetadataSettings;
use crate::frontend::execution::drive::module_listing::{
    ModuleListingInputs, maybe_handle_module_listing,
};
use crate::frontend::execution::drive::{config, filters, metadata, options, summary, validation};
use crate::frontend::log_format_has;
use crate::frontend::progress::{ProgressOutputConfig, StderrMode};
use crate::frontend::{
    arguments::{ChecksumThreadsSetting, ParsedArgs, StopRequest},
    execution::{
        FileListError, STREAM_IO_ERROR, SYNTAX_ERROR, chown::ParsedChown, exit_trailer,
        extract_operands, load_file_list_operands, open_file_list, operand_is_remote,
        parse_chown_argument, resolve_file_list_entries, resolve_files_from_source,
        resolve_iconv_setting,
    },
};
use core::client::{BatchConfig, BatchMode, HumanReadableMode};
use core::{
    message::{ProcessPhase, Role},
    rsync_error,
    server::server_argv::ArgvRefusal,
};
use engine::operand::{OperandKind, classify_operand};
use logging::VerbosityConfig;
use logging_sink::MessageSink;
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{self, IsTerminal, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use crate::frontend::execution::resolve_stop_options;

/// Reports a `-M` value a local transfer's server side refuses.
///
/// upstream: pipe.c:144-149 - the forked child refuses it with the remote
/// prefix and exits RERR_SYNTAX, then the parent reads EOF on the pipe and
/// exits RERR_STREAMIO from whine_about_eof() (io.c:309). The child is past
/// the parent's own parse_arguments() (options.c:3223 cleared
/// `am_starting_up`) and has not forked, so it is the lone `Receiver`:
/// 3.5.2 prints `... at pipe.c(149) [Receiver=3.5.2]`.
fn refuse_local_remote_option<Err: Write>(
    refusal: &ArgvRefusal,
    stderr: &mut MessageSink<Err>,
) -> i32 {
    let program = stderr.brand().client_program_name();
    let _ = stderr.write_escaped_line(&format!("{program}: {}", refusal.text));
    let child = Role::who_am_i(true, false, ProcessPhase::BeforeFork);
    fail_with_message(exit_trailer(SYNTAX_ERROR, child), stderr);
    let _ = writeln!(
        stderr.writer_mut(),
        "{program}: connection unexpectedly closed (0 bytes received so far) [{}]",
        Role::Sender.as_str()
    );
    fail_with_message(exit_trailer(STREAM_IO_ERROR, Role::Sender), stderr)
}

/// Reports the `--files-from` list of a local copy that opened but cannot be
/// read.
///
/// upstream: the sender reads its list with io.c read_line(), one byte at a time
/// through safe_read().
fn fail_with_unreadable_list<Err: Write>(error: &io::Error, stderr: &mut MessageSink<Err>) -> i32 {
    let role = Role::Sender;
    let line = logging::rsyserr_io(
        stderr.brand().client_program_name(),
        role.as_str(),
        "safe_read failed to read 1 bytes",
        error,
    );
    let _ = stderr.write_escaped_line(&line);
    fail_with_message(exit_trailer(STREAM_IO_ERROR, role), stderr)
}

/// Main entry point for CLI-driven transfers: parses all arguments, builds config, and runs.
pub(crate) fn execute<Out, Err>(
    parsed: ParsedArgs,
    stdout: &mut Out,
    stderr: &mut MessageSink<Err>,
) -> i32
where
    Out: Write,
    Err: Write,
{
    let mut parsed = parsed;
    let Some(client) = parsed.local_sender.take() else {
        return match translate(parsed, &mut Pass::process(), stdout, stderr) {
            Ok(translated) => run_translated(translated, stdout, stderr),
            Err(code) => code,
        };
    };
    // upstream: main() sets the process up from the client's own options,
    // which stay the sender's; pipe.c:131-149 local_child() re-parses `-M` in
    // the forked receiver alone, after clearing its log file and chmod modes.
    let mut pass = Pass::process();
    let mut run = match translate(*client, &mut pass, stdout, stderr) {
        Ok(translated) => translated,
        Err(code) => return code,
    };
    let receiver = match translate(parsed, &mut pass.receiver(), stdout, stderr) {
        Ok(translated) => translated,
        Err(code) => return code,
    };
    if run.log_file.is_none() {
        run.log_file = receiver.log_file;
    }
    let sender = std::mem::replace(&mut run.config, receiver.config);
    run.config = run.config.with_local_sender(sender);
    run_translated(run, stdout, stderr)
}

/// What a translation pass may do beyond turning options into a config.
///
/// upstream: main() runs the process setup once on the client's own options;
/// pipe.c:109-149 local_child() later re-runs parse_arguments() over `-M` in the
/// forked receiver without repeating it. The process pass owns every global and
/// every read a second pass must not repeat.
pub(crate) struct Pass {
    process: bool,
    /// The `--files-from` list the process pass read, replayed to a later pass
    /// so a list read from standard input is not read twice.
    file_list: Option<Vec<std::ffi::OsString>>,
    /// The `--files-from` list the process pass opened for a push or a pull.
    list_file: Option<protocol::FilesFromFile>,
    /// Whether the process pass opened a log file.
    logs: bool,
}

impl Pass {
    /// The process's own options: sets globals and reads files.
    const fn process() -> Self {
        Self {
            process: true,
            file_list: None,
            list_file: None,
            logs: false,
        }
    }

    /// The local receiver's option set, translated after the process pass.
    fn receiver(&self) -> Self {
        Self {
            process: false,
            file_list: self.file_list.clone(),
            list_file: self.list_file.clone(),
            logs: self.logs,
        }
    }

    const fn is_process(&self) -> bool {
        self.process
    }

    fn set_checksum_threads_policy(&self, policy: core::server::receiver::ChecksumThreadsPolicy) {
        if self.is_process() {
            core::server::receiver::set_checksum_threads_policy(policy);
        }
    }

    fn password(
        &self,
        command: Option<&std::ffi::OsStr>,
        file: Option<&Path>,
    ) -> Result<Option<Vec<u8>>, core::message::Message> {
        if self.is_process() {
            crate::frontend::password::resolve_password(command, file)
        } else {
            Ok(None)
        }
    }

    fn file_list_operands(
        &mut self,
        files_from: &[std::ffi::OsString],
        from0: bool,
    ) -> Result<Vec<std::ffi::OsString>, FileListError> {
        if let Some(list) = self.file_list.as_ref().filter(|_| !self.process) {
            return Ok(list.clone());
        }
        let list = load_file_list_operands(files_from, from0)?;
        self.file_list = Some(list.clone());
        Ok(list)
    }

    /// Opens the list of a push or a pull, which the transfer reads.
    fn list_file(
        &mut self,
        path: &Path,
    ) -> Result<protocol::FilesFromFile, core::message::Message> {
        if let Some(list) = self.list_file.as_ref().filter(|_| !self.process) {
            return Ok(list.clone());
        }
        let list = protocol::FilesFromFile::new(open_file_list(path)?);
        self.list_file = Some(list.clone());
        Ok(list)
    }

    /// upstream: pipe.c:137-141 clears the receiver's inherited log file, and
    /// a `-M--log-file` parsed after it (:144-149) opens the receiver's own.
    fn open_log_file(&mut self, path: &Path) -> Option<io::Result<File>> {
        if self.logs {
            return None;
        }
        self.logs = self.process;
        Some(open_log_file(path))
    }
}

/// A translated pass: the client config and the output settings the run
/// renders with.
pub(crate) struct Translated {
    config: core::client::ClientConfig,
    msgs_to_stderr: bool,
    stderr_mode: StderrMode,
    progress_mode: Option<crate::frontend::progress::ProgressMode>,
    human_readable_mode: HumanReadableMode,
    itemize_changes: bool,
    itemize_repeated: bool,
    stats_level: u8,
    verbosity: u8,
    list_only: bool,
    dry_run: bool,
    only_write_batch: bool,
    show_copy_method: bool,
    show_atimes: bool,
    show_crtimes: bool,
    out_format_template: Option<crate::frontend::out_format::OutFormat>,
    name_level: crate::frontend::progress::NameOutputLevel,
    name_overridden: bool,
    eight_bit_output: bool,
    log_file: Option<summary::LogFileConfig>,
}

/// Runs a translated pass.
fn run_translated<Out, Err>(
    translated: Translated,
    stdout: &mut Out,
    stderr: &mut MessageSink<Err>,
) -> i32
where
    Out: Write,
    Err: Write,
{
    // upstream: progress.c:296-300 checks `tcgetpgrp(STDOUT_FILENO)` to
    // suppress progress when the process is not in the foreground terminal
    // group. We detect terminal status on the output destination (stdout
    // by default, stderr when msgs_to_stderr is active) to decide between
    // `\r` (in-place overwrite on terminals) and `\n` (readable when piped).
    let progress_is_terminal = if translated.msgs_to_stderr {
        std::io::stderr().is_terminal()
    } else {
        std::io::stdout().is_terminal()
    };
    summary::execute_transfer(
        stdout,
        stderr,
        summary::TransferExecutionInputs {
            config: translated.config,
            msgs_to_stderr: translated.msgs_to_stderr,
            stderr_mode: translated.stderr_mode,
            progress_mode: translated.progress_mode,
            progress_output_config: ProgressOutputConfig {
                is_terminal: progress_is_terminal,
            },
            human_readable_mode: translated.human_readable_mode,
            itemize_changes: translated.itemize_changes,
            itemize_repeated: translated.itemize_repeated,
            stats_level: translated.stats_level,
            verbosity: translated.verbosity,
            list_only: translated.list_only,
            dry_run: translated.dry_run,
            // `--only-write-batch` (upstream `write_batch < 0`) drives the
            // `" (BATCH ONLY)"` speedup suffix in the summary trailer.
            only_write_batch: translated.only_write_batch,
            // `--info=copy` opts into the oc-rsync `Copy method` stats line.
            show_copy_method: translated.show_copy_method,
            // `-U`/`--atimes` and `--crtimes` add the ATIME/CRTIME columns to
            // `--list-only` output (upstream: generator.c list_file_entry()).
            show_atimes: translated.show_atimes,
            show_crtimes: translated.show_crtimes,
            out_format_template: translated.out_format_template.as_ref(),
            name_level: translated.name_level,
            name_overridden: translated.name_overridden,
            eight_bit_output: translated.eight_bit_output,
            log_file: translated.log_file,
        },
    )
}

/// Translates one parse into a client config, running the process setup only
/// on the process pass.
fn translate<Out, Err>(
    parsed: ParsedArgs,
    pass: &mut Pass,
    stdout: &mut Out,
    stderr: &mut MessageSink<Err>,
) -> Result<Translated, i32>
where
    Out: Write,
    Err: Write,
{
    let ParsedArgs {
        program_name,
        show_help,
        show_version,
        show_io_uring_status,
        show_lsm_status,
        human_readable,
        dry_run,
        list_only,
        remote_shell: _,
        remote_shell_from_env: _,
        connect_program,
        daemon_port,
        #[cfg(feature = "quic")]
        quic,
        #[cfg(feature = "quic")]
        quic_ca,
        #[cfg(feature = "quic")]
        quic_cert,
        #[cfg(feature = "quic")]
        quic_key,
        #[cfg(feature = "quic")]
        quic_cc,
        #[cfg(feature = "quic")]
        quic_window,
        #[cfg(feature = "quic")]
        quic_cipher,
        remote_options,
        refused_remote_option,
        local_sender: _,
        rsync_path: _,
        protect_args,
        old_args,
        address_mode,
        bind_address: bind_address_raw,
        sockopts,
        tcp_fastopen,
        blocking_io,
        archive,
        recursive,
        recursive_override,
        inc_recursive,
        dirs,
        delete_mode,
        delete_excluded,
        delete_missing_args,
        ignore_errors,
        backup,
        backup_dir,
        backup_suffix,
        checksum,
        checksum_choice,
        checksum_choice_arg: _,
        checksum_seed,
        size_only,
        ignore_times,
        ignore_existing,
        existing,
        ignore_missing_args,
        update,
        remainder: raw_remainder,
        bwlimit,
        max_delete,
        min_size,
        max_size,
        block_size,
        modify_window,
        compress: compress_flag,
        no_compress: _,
        compress_level,
        compress_choice,
        compress_threads,
        compress_count,
        skip_compress,
        open_noatime,
        no_open_noatime,
        iconv,
        owner,
        group,
        chown,
        copy_as,
        usermap,
        groupmap,
        chmod,
        perms,
        executability,
        super_mode,
        fake_super,
        times,
        omit_dir_times,
        omit_link_times,
        atimes,
        crtimes,
        acls,
        excludes: _,
        includes: _,
        compare_destinations,
        copy_destinations,
        link_destinations,
        exclude_from: _,
        include_from: _,
        filters: _,
        filter_order,
        cvs_exclude,
        apple_double_skip: _,
        rsync_filter_shortcuts: _,
        files_from,
        from0,
        info,
        debug,
        numeric_ids,
        hard_links,
        links,
        sparse,
        sparse_detect,
        fuzzy,
        copy_links,
        copy_dirlinks,
        copy_unsafe_links,
        keep_dirlinks,
        safe_links,
        munge_links,
        insecure_links,
        confine_root,
        trust_sender,
        server_mode: _,
        sender_mode: _,
        detach: _,
        daemon_mode: _,
        config: _,
        write_devices,
        devices,
        drop_devices,
        copy_devices,
        specials,
        force,
        qsort,
        relative,
        one_file_system,
        implied_dirs,
        mkpath,
        prune_empty_dirs,
        verbosity,
        quiet,
        progress: initial_progress,
        name_level: initial_name_level,
        name_overridden: initial_name_overridden,
        stats,
        eight_bit_output,
        partial,
        preallocate,
        fsync: fsync_option,
        io_uring_policy,
        io_uring_depth,
        zero_copy_policy,
        parallel_delta_scan,
        cow_policy,
        simd_override,
        delay_updates,
        delay_symlinks,
        niceness,
        partial_dir,
        temp_dir,
        log_file,
        log_file_format,
        write_batch,
        only_write_batch,
        read_batch,
        early_input,
        link_dests,
        remove_source_files,
        remove_sent_files,
        inplace,
        append,
        append_verify,
        msgs_to_stderr: msgs_to_stderr_option,
        stderr_mode,
        // Applied to stdout by `OutbufAdapter` in `frontend::run`.
        outbuf: _,
        max_alloc,
        itemize_changes,
        itemize_repeated,
        whole_file,
        xattrs,
        no_motd,
        password_file,
        password_command,
        protocol,
        timeout,
        contimeout,
        stop_options,
        out_format,
        // `--dparam` never reaches here: `run` routes it to the daemon-option
        // check first, as upstream's OPT_DAEMON does (options.c:920, 1788).
        dparam: _,
        no_iconv,
        prefer_aes_gcm,
        ssh_cipher: _ssh_cipher,
        ssh_connect_timeout: _ssh_connect_timeout,
        ssh_keepalive: _ssh_keepalive,
        ssh_identity: _ssh_identity,
        ssh_no_agent: _ssh_no_agent,
        ssh_strict_host_key_checking: _ssh_strict_host_key_checking,
        ssh_ipv6: _ssh_ipv6,
        ssh_port: _ssh_port,
        jump_host,
        rayon_threads,
        tokio_threads,
        checksum_threads,
    } = parsed;

    if pass.is_process()
        && let Some(level) = simd_override
        && let Err(previous) = checksums::set_simd_override(level)
    {
        let message = rsync_error!(
            1,
            format!(
                "--simd: cannot change SIMD level after initialization \
                 (was {}, requested {})",
                previous.as_cli_str(),
                level.as_cli_str(),
            )
        )
        .with_role(Role::Client);
        return Err(fail_with_message(message, stderr));
    }

    let password_file = password_file.map(PathBuf::from);
    let human_readable_setting = human_readable;
    let human_readable_mode = human_readable_setting.unwrap_or(HumanReadableMode::Grouped);
    let human_readable_enabled = human_readable_mode.is_enabled();
    let stderr_mode_setting = stderr_mode
        .as_ref()
        .and_then(|s| s.to_str())
        .and_then(StderrMode::from_str)
        .unwrap_or_default();

    let msgs_to_stderr_enabled = match stderr_mode_setting {
        StderrMode::All => true,
        StderrMode::Errors | StderrMode::Client => msgs_to_stderr_option.unwrap_or(false),
    };
    // Record the resolved routing so the post-execute final flush in
    // `frontend::mod` directs any leftover diagnostic events (e.g. the
    // backup notice emitted by the local-copy executor) to the same stream
    // the workflow itself uses. Without this, leftover Info events were
    // hardcoded to stderr and invisible to upstream tests that grep stdout.
    if pass.is_process() {
        crate::frontend::progress::diagnostic::set_msgs_to_stderr(msgs_to_stderr_enabled);
    }
    // Record `--8-bit-output` alongside the stderr routing so the notice render
    // boundary escapes a filename operand's bytes with the same `use_isprint`
    // switch upstream's `rwrite()` applies (log.c:691 `!allow_8bit_chars`).
    if pass.is_process() {
        crate::frontend::progress::diagnostic::set_eight_bit_output(eight_bit_output);
    }
    // Publish the same decision process-wide so the transfer engine's remote-frame
    // sink (a demuxed MSG_INFO/MSG_ERROR from the peer, written straight to the
    // terminal) escapes with the same switch. This mirrors upstream's file-scope
    // `allow_8bit_chars` global, which every `rwrite()` boundary reads (log.c:691).
    if pass.is_process() {
        logging::escape::set_eight_bit_output(eight_bit_output);
        // upstream: rsync.c:100-103 - a process that is not a server opens
        // `ic_chck` unless `-8` is in effect, so its terminal lines are checked
        // against the locale charset (log.c:652-686). This path is the client;
        // the server and daemon entry points never set it.
        logging::escape::set_message_charset_check(!eight_bit_output);
    }

    let verbosity_config = VerbosityConfig::from_verbose_level(verbosity);
    if pass.is_process() {
        logging::init(verbosity_config);
    }
    // The parser already folded `--quiet` into `verbosity = 0`, which is what
    // silences every verbosity-gated line. Upstream additionally keeps `quiet`
    // as its own global and consults it in the `FINFO` arm of `rwrite()`
    // (log.c:613-614), so a notice it prints at DEFAULT verbosity - `skipping
    // directory %s` (flist.c:1772) - still disappears under `-q`. Carrying the
    // flag past the parser is what makes those two states distinguishable.
    if pass.is_process() {
        logging::set_quiet(quiet);
        logging::set_groups_counts(human_readable_mode.groups_counts());
    }

    // Publish `--insecure-links` and `--confine-root` for the operator-path
    // ownership walk. Upstream reads its `insecure_links` and `confine_root`
    // globals from inside `ona_open()` (syscall.c:505, :520-532), so the answer
    // reaches every operator-path open without any of them naming the flags;
    // this is where oc gives those globals a value. Without the root, a
    // `--confine-root` transfer walks ownership but measures against nothing,
    // so a peer-named merge file resolving outside the root is read.
    //
    // Client side only. The daemon arm of `optout_allowed` reads the served
    // module's `insecure links` directive, which is not known until a module is
    // selected, and upstream is explicit that a peer-supplied
    // `--insecure-links` must never reach it (syscall.c:153-157). Leaving the
    // daemon on the default keeps the confinement fully engaged there.
    if pass.is_process() {
        fast_io::confinement::install_local_session(
            fast_io::confinement::LocalInsecureLinks::from_local_flag(insecure_links),
            confine_root.clone(),
        );
    }

    let rayon_thread_count = rayon_threads.and_then(|n| NonZeroUsize::new(n as usize));
    let tokio_thread_count = tokio_threads.and_then(|n| NonZeroUsize::new(n as usize));

    // Resolve `--checksum-threads` into the receiver's basis-signature policy
    // and, for the capped form, an implied rayon pool size. This is an
    // oc-only local performance knob: it is never forwarded to the remote
    // server and never changes wire bytes (the signature is byte-identical
    // regardless of thread count).
    let checksum_rayon_cap = match checksum_threads {
        Some(ChecksumThreadsSetting::Auto) => {
            pass.set_checksum_threads_policy(core::server::receiver::ChecksumThreadsPolicy::Auto);
            None
        }
        Some(ChecksumThreadsSetting::Sequential) => {
            pass.set_checksum_threads_policy(
                core::server::receiver::ChecksumThreadsPolicy::Sequential,
            );
            None
        }
        Some(ChecksumThreadsSetting::Capped(n)) => {
            pass.set_checksum_threads_policy(core::server::receiver::ChecksumThreadsPolicy::Auto);
            NonZeroUsize::new(n as usize)
        }
        None => None,
    };

    // `--rayon-threads` takes precedence over the `--checksum-threads=N` cap
    // when both are supplied; either way the global pool is installed once.
    if pass.is_process()
        && let Some(threads) = rayon_thread_count.or(checksum_rayon_cap)
    {
        super::super::thread_tunables::install_rayon_thread_count(threads, stderr);
    }

    validate_stdin_sources_conflict(password_file.as_deref(), &files_from, stderr)?;

    // Resolve daemon password from the available sources in precedence order:
    // --password-command > --password-file > RSYNC_PASSWORD (handled later in core)
    let password_override =
        match pass.password(password_command.as_deref(), password_file.as_deref()) {
            Ok(password) => password,
            Err(message) => return Err(fail_with_message(message, stderr)),
        };

    let timeout_setting = resolve_timeout(timeout.as_ref(), stderr)?;

    let connect_timeout_setting = resolve_timeout(contimeout.as_ref(), stderr)?;

    let stop_request = match resolve_stop_options(&stop_options) {
        Ok(request) => request,
        Err(message) => return Err(fail_with_option_error(message, stderr)),
    };

    if let Some(code) = maybe_print_help_or_version(
        show_help,
        show_version,
        show_io_uring_status,
        show_lsm_status,
        program_name,
        stdout,
    ) {
        return Err(code);
    }

    refuse_unsafe_munge_links(munge_links.unwrap_or(false), Path::new("/"), stderr)?;

    let bind_address = resolve_bind_address(bind_address_raw.as_ref(), stderr)?;

    if let Some(refusal) = refused_remote_option {
        return Err(refuse_local_remote_option(&refusal, stderr));
    }

    let mut remainder = match extract_operands(raw_remainder) {
        Ok(operands) => operands,
        Err(unsupported) => {
            // upstream: options.c:982 option_error() prints the token through
            // rprintf(FERROR, ...), so log.c:691 escapes a control byte in it.
            let line = unsupported.refusal_line(stderr.brand().client_program_name());
            let _ = stderr.write_escaped_line(&line);
            return Err(fail_with_message(unsupported.to_message(), stderr));
        }
    };

    // upstream: batch.c:306-312 elides `cooked_argv`, the operands as parsed,
    // from the replay script; keep them before any expansion or
    // `--files-from` merging rewrites the list.
    let cooked_operands = remainder.clone();

    // A POSIX shell expands wildcards before upstream rsync sees its argv;
    // cmd.exe and PowerShell do not, so the client does it here instead.
    #[cfg(windows)]
    {
        remainder = crate::frontend::execution::expand_source_operands(remainder);
    }

    // upstream: rsync 3.5.3 options.c parse_arguments() - with `--files-from`
    // the list names the files, so there is one source and at most one
    // destination. Without any operand, main.c start_client() prints the usage.
    if !files_from.is_empty() && (remainder.is_empty() || remainder.len() > 2) {
        return Err(refuse_operand_count(program_name, stderr));
    }

    // upstream: options.c parse_arguments() - `if (argc < 2 && !read_batch &&
    // !am_server) list_only |= 1;`. A single source with no destination implies
    // list-only mode regardless of transport: a local path (`rsync src/`), an
    // SSH source (`rsync host:path`), or a daemon module (`host::module`,
    // `rsync://host/module`) all list their contents instead of erroring "need
    // source and destination".
    let lists_only_operand = remainder.len() == 1 && read_batch.is_none();
    // The names of a list replace a local source, so the operands need a
    // destination to stay apart from it. A listing never uses it.
    if lists_only_operand && !files_from.is_empty() && !operand_is_remote(&remainder[0]) {
        remainder.push(std::ffi::OsString::from("."));
    }

    // `--protocol` is resolved once operands are known: upstream accepts it on a
    // local copy (setup_protocol runs there too). A local copy uses it only for
    // the protocol-gated `--stats` lines; a legacy (< 28) value is validated
    // against the wire range only when an operand is remote.
    let has_remote_operand = remainder.iter().any(|op| operand_is_remote(op));
    // upstream: main.c:1608-1635 start_client() - a remote first operand makes
    // the client the receiver; anything else leaves it the sender.
    let client_role = if remainder.first().is_some_and(|op| operand_is_remote(op)) {
        Role::PreForkReceiver
    } else {
        Role::Sender
    };
    // upstream: rsync.c:136-145 setup_iconv() runs once the client knows its
    // role (main.c:686-700, after the transport is set up), so --help and
    // --version never reach it and its trailer names the sender or Receiver.
    let local_copy = !has_remote_operand;
    let iconv_setting = match resolve_iconv_setting(iconv.as_deref(), no_iconv, local_copy) {
        Ok(setting) => setting,
        Err(message) => return Err(fail_with_setup_error(message, client_role, stderr)),
    };
    let desired_protocol =
        resolve_desired_protocol(protocol.as_ref(), has_remote_operand, client_role, stderr)?;

    // upstream: options.c:2509-2513 `if (do_stats) parse_output_words("stats2", ...)`
    // (or "stats3" with `-vv`). The legacy `--stats` flag maps to level 2; with
    // higher verbosity it bumps to level 3. A subsequent `--info=statsN` token
    // overrides this default inside `parse_info_settings`.
    let initial_stats_level: u8 = if stats {
        if verbosity > 1 { 3 } else { 2 }
    } else {
        0
    };

    let settings_inputs = options::SettingsInputs {
        info: &info,
        debug: &debug,
        itemize_changes,
        out_format: out_format.as_ref(),
        initial_progress,
        initial_stats_level,
        initial_name_level,
        initial_name_overridden,
        bwlimit: &bwlimit,
        max_delete: &max_delete,
        min_size: &min_size,
        max_size: &max_size,
        block_size: &block_size,
        max_alloc: &max_alloc,
        modify_window: &modify_window,
        compress_flag,
        compress_count,
        compress_level: &compress_level,
        compress_choice: &compress_choice,
        compress_threads: &compress_threads,
        skip_compress: &skip_compress,
        log_file: log_file.as_ref(),
        log_file_format: log_file_format.as_ref(),
    };

    let options::DerivedSettings {
        out_format_template,
        progress_mode,
        stats_level,
        name_level,
        name_overridden,
        show_copy_method,
        debug_flags_list,
        info_flags_list,
        bandwidth_limit,
        max_delete_limit,
        min_size_limit,
        max_size_limit,
        block_size_override,
        max_alloc_limit,
        modify_window_setting,
        compress,
        compression_level_override,
        skip_compress_spec,
        compression_setting,
        compression_algorithm,
        compress_choice_name,
        compress_request,
        compression_threads,
        log_file_path,
        log_file_template,
    } = match options::derive_settings(stdout, stderr, settings_inputs) {
        options::SettingsOutcome::Proceed(settings) => *settings,
        options::SettingsOutcome::Exit(code) => return Err(code),
    };

    let log_file_path_buf = log_file_path.as_ref().map(PathBuf::from);

    let numeric_ids_option = numeric_ids;
    let whole_file_option = whole_file;
    let open_noatime_setting = if open_noatime {
        Some(true)
    } else if no_open_noatime {
        Some(false)
    } else {
        None
    };
    let open_noatime_enabled = open_noatime_setting.unwrap_or(false);

    #[allow(unused_variables)] // REASON: used on unix or windows with feature "acl"
    let preserve_acls = acls.unwrap_or(false);

    validate_feature_support(preserve_acls, xattrs, stderr)?;

    let parsed_chown = match chown.as_ref() {
        Some(value) => match parse_chown_argument(value.as_os_str()) {
            Ok(parsed) => Some(parsed),
            Err(message) => return Err(fail_with_message(message, stderr)),
        },
        None => None,
    };

    let owner_override_value = parsed_chown
        .as_ref()
        .and_then(|value: &ParsedChown| value.owner());
    let group_override_value = parsed_chown
        .as_ref()
        .and_then(|value: &ParsedChown| value.group());

    // upstream: options.c:3147 - only open files_from locally when the spec
    // is NOT a hostspec. Remote files-from (`:path` or `host:path`) are read
    // by the server, so the client never opens them.
    let files_from_resolved = resolve_files_from_source(&files_from);
    // upstream: main.c:1657-1661 start_client() - rprintf(FERROR) and
    // exit_cleanup(RERR_SYNTAX) once both operands proved local. --read-batch
    // takes the other branch (main.c:1670) and never gets here.
    if files_from_resolved.is_remote() && !has_remote_operand && read_batch.is_none() {
        let cause = rsync_error!(
            1,
            "--files-from cannot be remote when the transfer is local"
        );
        return Err(fail_with_setup_error(cause, Role::Sender, stderr));
    }
    // upstream: options.c opens the list here, and the transfer reads it once:
    // flist.c send_file_list() on a push, start_filesfrom_forwarding() on a pull.
    // A pipe or standard input gives its names only once, so a push or a pull
    // gets the open list and nothing is read here.
    let mut files_from_file = None;
    let mut file_list_operands = if files_from_resolved.is_remote() {
        Vec::new()
    } else if has_remote_operand {
        if let core::client::FilesFromSource::LocalFile(path) = &files_from_resolved {
            match pass.list_file(path) {
                Ok(list) => files_from_file = Some(list),
                Err(message) => return Err(fail_with_message(message, stderr)),
            }
        }
        Vec::new()
    } else {
        match pass.file_list_operands(&files_from, from0) {
            Ok(operands) => operands,
            Err(FileListError::Open(message)) => return Err(fail_with_message(message, stderr)),
            // upstream: flist.c send_file_list() - the sender enters its source
            // before it reads the list. The run goes on with no names and
            // reports the source.
            Err(FileListError::Read(_))
                if remainder.first().is_some_and(|source| {
                    engine::local_copy::files_from_base_failure(Path::new(source)).is_some()
                }) =>
            {
                Vec::new()
            }
            Err(FileListError::Read(error)) => {
                return Err(fail_with_unreadable_list(&error, stderr));
            }
        }
    };

    let files_from_active = !files_from.is_empty();
    let empty_file_list = files_from_active && !has_remote_operand && file_list_operands.is_empty();

    // upstream: main.c:693, flist.c:2875-2880 - the sender of a local copy enters
    // the source argument and takes the names from the list. A split run needs
    // both; the operands below hold the two already joined.
    let listed_names = (files_from_active
        && !has_remote_operand
        && core::client::local_copy_options_use_server_child(
            &niceness,
            &remote_options,
            list_only || lists_only_operand,
            write_batch.is_some() || only_write_batch.is_some() || read_batch.is_some(),
        ))
    .then(|| remainder.first().cloned())
    .flatten()
    .map(|base| core::client::ListedNames {
        base,
        names: file_list_operands.clone(),
    });

    resolve_file_list_entries(
        &mut file_list_operands,
        &remainder,
        relative.unwrap_or(false),
        files_from_active,
    );

    if let Some(exit_code) = maybe_handle_module_listing(
        stdout,
        stderr,
        ModuleListingInputs {
            file_list_operands: &file_list_operands,
            remainder: &remainder,
            daemon_port,
            #[cfg(feature = "quic")]
            quic,
            #[cfg(feature = "quic")]
            quic_ca: quic_ca.as_deref(),
            #[cfg(feature = "quic")]
            quic_cert: quic_cert.as_deref(),
            #[cfg(feature = "quic")]
            quic_key: quic_key.as_deref(),
            #[cfg(feature = "quic")]
            quic_cc,
            #[cfg(feature = "quic")]
            quic_window,
            #[cfg(feature = "quic")]
            quic_cipher,
            desired_protocol,
            password_override: password_override.clone(),
            no_motd,
            address_mode,
            bind_address: bind_address.as_ref(),
            connect_program: connect_program.as_ref(),
            // upstream: main.c:1633 - only an explicit `-e` carries a
            // daemon listing over a remote shell.
            remote_shell: parsed
                .remote_shell
                .as_ref()
                .filter(|_| !parsed.remote_shell_from_env),
            rsync_path: parsed.rsync_path.as_ref(),
            timeout_setting,
            connect_timeout_setting,
            sockopts: sockopts.as_ref(),
            tcp_fastopen,
            blocking_io,
        },
    ) {
        return Err(exit_code);
    }

    let implied_dirs_option = implied_dirs;

    // upstream: options.c:2764-2769 - `if (files_from) { if (recurse == 1)
    // recurse = 0; ... }`. Only the value `-a` implies (recurse == 1,
    // options.c:1923-1924 `if (!recurse) recurse = 1`) is cleared; an explicit `-r`
    // sets recurse == 2 (options.c:661 `POPT_ARG_VAL, &recurse, 2`) and
    // SURVIVES --files-from, so upstream still recurses into a directory named
    // in the list and still packs the compact `r` letter (options.c:3436).
    //
    // `recursive_override` is `Some(true)` exactly for the forms whose recursion
    // outlives a files-from list (explicit `-r`, and `--old-dirs`), and `None`
    // when recursion is only implied by `-a`. Clearing recursion unconditionally
    // here dropped every directory named in a --files-from list: the transfer
    // silently copied nothing where upstream copied the whole subtree.
    let recursive_effective = if files_from_active {
        recursive && recursive_override == Some(true)
    } else {
        recursive
    };

    // upstream: options.c:668 - `-d` sets `xfer_dirs = 2`. Capture that before
    // the files-from default below folds the implied `xfer_dirs = 1` into the
    // same flag, because the compact `d` letter is packed only for the explicit
    // level (options.c:3368-3370).
    let dirs_explicit = dirs == Some(true);

    // upstream: options.c:2767-2768 - `if (xfer_dirs < 0) xfer_dirs = 1;` when
    // files_from is active. This is the implied level, not an explicit `-d`.
    let dirs = if files_from_active { Some(true) } else { dirs };

    // upstream: compat.c:747-775 - a local transfer negotiates compat_flags
    // between its sender and receiving child, and batch.c records them in the
    // batch header so a reader decodes the file list and delta stream the
    // same way.
    //
    // CF_INC_RECURSE follows set_allow_inc_recurse() (compat.c:167-185); the
    // engine then writes the file list in the incremental layout the bit
    // promises, which an inc-recursive reader requires (flist.c:3333).
    let local_batch_compat_flags = {
        use protocol::CompatibilityFlags;
        // upstream: compat.c:764-765 - a local transfer's child advertises 'u',
        // so CF_ID0_NAMES is set and the post-flist id lists carry the name of
        // id 0 (uidlist.c:431-438).
        let flags = CompatibilityFlags::SAFE_FILE_LIST
            | CompatibilityFlags::AVOID_XATTR_OPTIMIZATION
            | CompatibilityFlags::CHECKSUM_SEED_FIX
            | CompatibilityFlags::INPLACE_PARTIAL_DIR
            | CompatibilityFlags::ID0_NAMES
            | CompatibilityFlags::VARINT_FLIST_FLAGS;
        let flags = if local_batch_inc_recurse(
            recursive_effective,
            inc_recursive,
            qsort,
            &delete_mode,
            delay_updates,
            delay_symlinks,
            prune_empty_dirs.unwrap_or(false),
        ) {
            flags | CompatibilityFlags::INC_RECURSE
        } else {
            flags
        };
        #[cfg(unix)]
        let flags = flags | CompatibilityFlags::SYMLINK_TIMES;
        // upstream: compat.c:753-755 - CF_SYMLINK_ICONV is gated on
        // `#ifdef ICONV_OPTION`. Mirror that with the `iconv` cargo feature
        // so batch headers from iconv-less builds do not advertise a
        // capability the writer cannot honour.
        #[cfg(all(unix, feature = "iconv"))]
        let flags = flags | CompatibilityFlags::SYMLINK_ICONV;
        flags.bits() as i32
    };

    // upstream: compat.c:847-850 setup_protocol() -
    //   if (!checksum_seed) checksum_seed = time(NULL) ^ (getpid() << 6);
    //   write_int(f_out, checksum_seed);
    // The finalised seed is what io.c:2892 start_write_batch() records in the
    // batch header, so an explicit --checksum-seed=N (options.c:913) must flow
    // through unchanged and only an unset seed is derived from time/pid.
    let batch_checksum_seed = explicit_batch_seed(checksum_seed).unwrap_or_else(derive_batch_seed);

    // upstream: batch.c:298 - write_arg(raw_argv[0]) writes the exact binary
    // path the user invoked into the generated BATCH.sh, byte for byte.
    let invoker = std::env::args_os()
        .next()
        .unwrap_or_else(|| std::ffi::OsString::from("oc-rsync"));

    // upstream: io.c:2889 write_int(batch_fd, protocol_version) - the header
    // records the protocol the run speaks, which `--protocol` lowers on a local
    // copy too, so a batch can be written for an older reader.
    let batch_protocol = i32::from(
        desired_protocol
            .unwrap_or(protocol::ProtocolVersion::NEWEST)
            .as_u8(),
    );

    let batch_config = if let Some(ref path) = write_batch {
        Some(
            BatchConfig::new(
                BatchMode::Write,
                path.to_string_lossy().into_owned(),
                batch_protocol,
            )
            .with_compat_flags(local_batch_compat_flags)
            .with_checksum_seed(batch_checksum_seed)
            .with_invoker(invoker),
        )
    } else if let Some(ref path) = only_write_batch {
        Some(
            BatchConfig::new(
                BatchMode::OnlyWrite,
                path.to_string_lossy().into_owned(),
                batch_protocol,
            )
            .with_compat_flags(local_batch_compat_flags)
            .with_checksum_seed(batch_checksum_seed)
            .with_invoker(invoker),
        )
    } else {
        read_batch.as_ref().map(|path| {
            // upstream: compat.c:617 - the reader refuses a batch newer than
            // the protocol it runs, so `--protocol` is the replay ceiling.
            BatchConfig::new(
                BatchMode::Read,
                path.to_string_lossy().into_owned(),
                batch_protocol,
            )
        })
    };

    let numeric_ids = numeric_ids_option.unwrap_or(false);

    let mut log_file_for_local = None;
    if let (Some(path), Some(template)) = (log_file_path_buf.as_ref(), log_file_template.as_ref()) {
        match pass.open_log_file(path) {
            None => {}
            Some(Ok(file)) => {
                log_file_for_local = Some(summary::LogFileConfig {
                    // upstream: log.c:179-204 logit() - every log-file line is
                    // stamped with `%Y/%m/%d %H:%M:%S [pid] `.
                    file: logging_sink::logfile::LogFileWriter::new(file),
                    format: template.clone(),
                });
            }
            // upstream: log.c:268-281 logfile_open() - a log file that cannot
            // be opened is reported and ignored; the transfer carries on.
            Some(Err(error)) => {
                let line = logging::rsyserr_io(
                    stderr.brand().client_program_name(),
                    "client",
                    format_args!("failed to open log-file {}", path.display()),
                    &error,
                );
                let _ = stderr.write_escaped_line(&line);
                let _ = writeln!(stdout, "Ignoring \"log file\" setting.");
            }
        }
    }

    // Build transfer operands early so we can check if this is a daemon transfer.
    // upstream: flist.c:2876 - source dir is chdir target, not a transfer source
    // `has_remote_operand` was computed above (protocol resolution needs it).
    let mut transfer_operands = Vec::with_capacity(file_list_operands.len() + remainder.len());
    if files_from_active && !file_list_operands.is_empty() {
        if has_remote_operand {
            // Daemon transfer with --files-from: pass the source directory and
            // destination as operands. The generator reads the file list from
            // files_from_path and uses the source dir as base_dir for resolving
            // relative filenames. Individual file entries must NOT be operands -
            // they corrupt the generator's base_dir derivation (paths.first()).
            // upstream: main.c:1458 client_run(), flist.c:2876 - argv[0] is the chdir
            // target, filesfrom_fd is a separate channel.
            transfer_operands.extend(remainder);
        } else {
            // Local copy with --files-from: file entries are the source operands.
            // The source dir served only as the base for resolving entries.
            transfer_operands.append(&mut file_list_operands);
            if let Some(dest) = remainder.last() {
                transfer_operands.push(dest.clone());
            }
        }
    } else {
        // No --files-from, or a list that names no entry. For the latter
        // `empty_file_list` says that the source operand is only the directory
        // the list is relative to: both operands are still checked, and nothing
        // is transferred.
        transfer_operands.append(&mut file_list_operands);
        transfer_operands.extend(remainder);
    }

    let is_daemon_transfer = transfer_operands.iter().any(|op| operand_is_remote(op));
    if !is_daemon_transfer
        && let Some(exit_code) = validation::validate_local_only_options(
            password_override.is_some(),
            password_file.is_some() || password_command.is_some(),
            connect_program.as_ref(),
            parsed.rsync_path.as_ref(),
            stderr,
        )
    {
        return Err(exit_code);
    }

    ensure_transfer_operands_present(&transfer_operands, program_name, stdout, stderr)?;

    let has_daemon_operand = transfer_operands
        .iter()
        .any(|op| classify_operand(op) == OperandKind::Daemon);
    if let Some(exit_code) = validation::validate_contimeout_needs_daemon(
        connect_timeout_setting.as_seconds().is_some(),
        has_daemon_operand,
        stderr,
    ) {
        return Err(exit_code);
    }

    // upstream: batch.c:292 write_batch_shell_file() - the replay script reconstructs the original
    // command's pass-through options (transfer-affecting flags like -a/-z/
    // --numeric-ids) from raw_argv, eliding the filename operands. Capture the
    // raw argv and operands so the batch script generator can re-emit them.
    let batch_config = batch_config.map(|cfg| {
        // upstream: flist.c:3166-3167 - the writer omits the post-flist id-lists under
        // --numeric-ids (numeric_ids is not a recorded stream flag), so carry it
        // into the batch config for both write and read modes.
        let cfg = cfg.with_numeric_ids(numeric_ids);
        if cfg.is_write_mode() {
            cfg.with_replay_args(std::env::args_os())
                .with_operands(cooked_operands)
        } else {
            cfg
        }
    });

    // upstream: options.c:861 - `--list-only` sets `list_only = 2`, the explicit
    // form that server_options() forwards as `--list-only` (options.c:3477
    // `list_only > 1`). The implicit `list_only |= 1` never reaches 2, so
    // it is never forwarded. Capture the explicit bit before the OR.
    let list_only_arg = list_only;
    let list_only = list_only || lists_only_operand;

    // upstream: options.c:2782-2783 - relative_paths defaults to 1 when files_from
    let effective_relative = if files_from_active && relative.is_none() {
        Some(true)
    } else {
        relative
    };

    // upstream: options.c:2784-2785 - `if (!relative_paths) implied_dirs = 0;`.
    // Implied directories only exist for relative-rooted transfer paths, so
    // when relative paths are disabled implied_dirs is forced off regardless
    // of any explicit `--implied-dirs`. Otherwise it defaults on.
    let implied_dirs = effective_relative.unwrap_or(false) && implied_dirs_option.unwrap_or(true);

    let metadata = match metadata::compute_metadata_settings(metadata::MetadataInputs {
        archive,
        parsed_chown: parsed_chown.as_ref(),
        owner,
        group,
        executability,
        usermap: usermap.as_ref(),
        groupmap: groupmap.as_ref(),
        perms,
        super_mode,
        times,
        atimes,
        crtimes,
        omit_dir_times,
        omit_link_times,
        devices,
        specials,
        hard_links,
        links,
        sparse,
        copy_links,
        copy_unsafe_links,
        keep_dirlinks,
        relative: effective_relative,
        one_file_system,
        chmod: &chmod,
    }) {
        Ok(settings) => settings,
        Err(message) => return Err(fail_with_option_error(message, stderr)),
    };

    let MetadataSettings {
        preserve_owner,
        preserve_group,
        preserve_executability,
        preserve_permissions,
        preserve_times,
        preserve_atimes,
        preserve_crtimes,
        omit_dir_times: omit_dir_times_setting,
        omit_link_times: omit_link_times_setting,
        preserve_devices,
        preserve_specials,
        preserve_hard_links,
        preserve_symlinks,
        sparse,
        copy_links,
        copy_unsafe_links,
        keep_dirlinks: keep_dirlinks_flag,
        relative,
        one_file_system,
        chmod_modifiers,
        user_mapping,
        group_mapping,
    } = metadata;

    let prune_empty_dirs_flag = prune_empty_dirs.unwrap_or(false);
    let fsync_flag = fsync_option.unwrap_or(false);
    let append_enabled = append.unwrap_or(false);
    // upstream: options.c:3031-3049 - `--append` and `--write-devices` each
    // force the global inplace flag on. Both live in
    // `engine::write_strategy::implies_inplace`, the single owner of the rule,
    // so this front end and the `ServerConfig` promotion cannot drift apart.
    let inplace_enabled = engine::write_strategy::implies_inplace(
        inplace.unwrap_or(false),
        append_enabled,
        write_devices.unwrap_or(false),
    );
    let whole_file_enabled = whole_file_option;

    let checksum_for_config = checksum.unwrap_or(false);
    let fuzzy_level_value = fuzzy.unwrap_or(0);

    // upstream: options.c:2967-2979,2997,3499-3510 - the resolved
    // out-format string tells the server which placeholders it uses. Upstream
    // derives `stdout_format_has_i` from that resolved string, not from the `-i`
    // flag: an explicit `--out-format` without `%i` clears it even under `-i`
    // (so the server arg becomes `%o` or `X`), while `-i` alone installs the
    // default `"%i %n%L"` format whose `%i` is forwarded via `--log-format=%i`.
    // A `%o` directive (without `%i`) forwards `--log-format=%o`; a format with
    // neither `%i` nor `%o` forwards the placeholder `--log-format=X` for a
    // non-verbose client.
    let out_format_forwards_i = match out_format.as_ref() {
        Some(fmt) => log_format_has(fmt, 'i'),
        None => itemize_changes,
    };
    let out_format_has_operation = out_format
        .as_ref()
        .is_some_and(|fmt| !log_format_has(fmt, 'i') && log_format_has(fmt, 'o'));
    let out_format_placeholder = out_format
        .as_ref()
        .is_some_and(|fmt| !log_format_has(fmt, 'i') && !log_format_has(fmt, 'o'));
    // A custom `--out-format` was supplied: route remote per-file output through
    // the client's out-format renderer (default `-v`/`-i` keep the server line).
    let render_out_format_locally = out_format.is_some();

    let config_inputs = config::ConfigInputs {
        transfer_operands,
        desired_protocol,
        address_mode,
        connect_program: connect_program.clone(),
        bind_address,
        sockopts: sockopts.clone(),
        tcp_fastopen,
        daemon_port,
        #[cfg(feature = "quic")]
        quic,
        #[cfg(feature = "quic")]
        quic_ca,
        #[cfg(feature = "quic")]
        quic_cert,
        #[cfg(feature = "quic")]
        quic_key,
        #[cfg(feature = "quic")]
        quic_cc,
        #[cfg(feature = "quic")]
        quic_window,
        #[cfg(feature = "quic")]
        quic_cipher,
        blocking_io,
        dry_run,
        list_only,
        list_only_arg,
        quiet,
        msgs2stderr: msgs_to_stderr_option,
        recursive: recursive_effective,
        dirs,
        dirs_explicit,
        delete_mode,
        delete_excluded,
        delete_missing_args,
        ignore_errors: ignore_errors.unwrap_or(false),
        max_delete_limit,
        min_size_limit,
        max_size_limit,
        block_size_override,
        rayon_threads: rayon_thread_count,
        tokio_threads: tokio_thread_count,
        max_alloc: max_alloc_limit,
        max_alloc_arg: max_alloc
            .as_ref()
            .map(|arg| arg.to_string_lossy().into_owned()),
        backup,
        backup_dir: backup_dir.map(PathBuf::from),
        backup_suffix,
        bandwidth_limit,
        compression_setting,
        compress,
        compression_level_override,
        compression_algorithm,
        compress_choice_name,
        compress_request,
        compression_threads,
        open_noatime: open_noatime_enabled,
        owner: preserve_owner,
        owner_override: owner_override_value,
        group: preserve_group,
        group_override: group_override_value,
        copy_as,
        chmod_modifiers,
        user_mapping,
        group_mapping,
        executability: preserve_executability,
        permissions: preserve_permissions,
        fake_super: fake_super.unwrap_or(false),
        super_mode,
        times: preserve_times,
        // The u8 level (0/1/2) drives the doubled `-UU` compact letter; the
        // boolean `preserve_atimes` derived from it still governs local metadata
        // application.
        atimes: atimes.unwrap_or(0),
        crtimes: preserve_crtimes,
        modify_window_setting,
        omit_dir_times: omit_dir_times_setting,
        omit_link_times: omit_link_times_setting,
        devices: preserve_devices,
        copy_devices,
        write_devices: write_devices.unwrap_or(false),
        specials: preserve_specials,
        drop_devices,
        force_replacements: force.unwrap_or(false),
        checksum: checksum_for_config,
        checksum_seed,
        size_only,
        ignore_times,
        ignore_existing,
        existing_only: existing,
        ignore_missing_args,
        update,
        numeric_ids,
        hard_links: preserve_hard_links,
        sparse,
        sparse_detect: sparse_detect.unwrap_or(engine::SparseDetectStrategy::Auto),
        copy_links,
        copy_dirlinks,
        copy_unsafe_links,
        keep_dirlinks: keep_dirlinks_flag,
        safe_links,
        munge_links: munge_links.unwrap_or(false),
        insecure_links,
        confine_root,
        trust_sender,
        fuzzy_level: fuzzy_level_value,
        links: preserve_symlinks,
        relative_paths: relative,
        one_file_system,
        implied_dirs,
        human_readable: human_readable_enabled,
        mkpath,
        prune_empty_dirs: prune_empty_dirs_flag,
        qsort,
        inc_recursive_send: inc_recursive,
        verbosity,
        progress_mode,
        stats: stats_level > 0,
        debug_flags_list,
        info_flags_list,
        partial,
        preallocate,
        fsync: fsync_flag,
        io_uring_policy,
        io_uring_depth,
        zero_copy_policy,
        parallel_delta_scan,
        cow_policy,
        partial_dir,
        temp_dir,
        delay_updates,
        delay_symlinks,
        niceness,
        link_dests,
        remove_source_files,
        remove_sent_files,
        out_format_forwards_i,
        render_out_format_locally,
        out_format_has_operation,
        out_format_placeholder,
        inplace: inplace_enabled,
        append: append_enabled,
        append_verify,
        whole_file: whole_file_enabled,
        timeout: timeout_setting,
        connect_timeout: connect_timeout_setting,
        stop_deadline: stop_request.as_ref().map(StopRequest::deadline),
        checksum_choice,
        compare_destinations,
        copy_destinations,
        link_destinations,
        #[cfg(all(any(unix, windows), feature = "acl"))]
        preserve_acls,
        #[cfg(all(any(unix, windows), feature = "xattr"))]
        xattrs: xattrs.unwrap_or(0),
        skip_compress_spec,
        cvs_exclude,
        itemize_changes,
        out_format_template: out_format_template.clone(),
        log_file_template,
        name_level,
        iconv: iconv_setting,
        remote_shell: parsed.remote_shell.clone(),
        remote_shell_from_env: parsed.remote_shell_from_env,
        rsync_path: parsed.rsync_path.clone(),
        early_input: early_input.map(PathBuf::from),
        prefer_aes_gcm,
        protect_args,
        old_args,
        jump_hosts: jump_host,
        batch_config,
        no_motd,
        password_override,
        remote_options,
        files_from: files_from_resolved,
        from0,
        empty_file_list,
        listed_names,
        files_from_file,
    };

    let builder = config::build_base_config(config_inputs);

    let filter_inputs = filters::FilterInputs {
        order: filter_order,
        from0,
    };

    let mut builder = filters::apply_filters(builder, filter_inputs, stderr)?;

    // upstream: main.c:output_summary() prints the totals at INFO_GTE(STATS, 1)
    // (`--stats` or `-v`), and log.c:log_exit() writes them to a log file
    // otherwise. Only then does a local copy pay for the wire model.
    if stats_level > 0 || verbosity > 0 || log_file_path_buf.is_some() {
        let totals = engine::local_copy::WireTotals::new(
            protocol::ProtocolVersion::try_from(batch_protocol as u8)
                .unwrap_or(protocol::ProtocolVersion::NEWEST),
            protocol::CompatibilityFlags::from_bits(local_batch_compat_flags as u32),
        )
        .with_itemize_unchanged(matches!(
            name_level,
            crate::frontend::progress::NameOutputLevel::UpdatedAndUnchanged
        ))
        // upstream: main.c:882 - `INFO_GTE(NAME, 1) || stdout_format_has_i`;
        // `-v` raises NAME to 1 unless `--info=name0` overrode it.
        .with_created_directory_notice(
            out_format_forwards_i
                || if name_overridden {
                    !matches!(
                        name_level,
                        crate::frontend::progress::NameOutputLevel::Disabled
                    )
                } else {
                    verbosity > 0
                },
        )
        // upstream: log.c:1192-1201 - the server half sends deleted names
        // only under `INFO_GTE(DEL, 1) || stdout_format`; options.c:2976-2995
        // sets `stdout_format` from `--out-format`, `-i` or `INFO_GTE(NAME, 1)`.
        .with_deletion_reports(
            out_format.is_some()
                || itemize_changes
                || logging::info_gte(logging::InfoFlag::Del, 1)
                || logging::info_gte(logging::InfoFlag::Name, 1),
        );
        builder = builder.wire_totals(Some(totals));
    }

    if let Err(conflict) = builder.validate() {
        // upstream: options.c snprintf()s each conflict into err_buf and
        // returns 0, so option_error() prints it as its own line.
        let message = rsync_error!(1, "{}", conflict).with_role(Role::Client);
        return Err(fail_with_option_error(message, stderr));
    }

    let config = builder.build();

    Ok(Translated {
        config,
        msgs_to_stderr: msgs_to_stderr_enabled,
        stderr_mode: stderr_mode_setting,
        progress_mode,
        human_readable_mode,
        itemize_changes,
        itemize_repeated,
        stats_level,
        verbosity,
        list_only,
        dry_run,
        only_write_batch: only_write_batch.is_some(),
        show_copy_method,
        show_atimes: preserve_atimes,
        show_crtimes: preserve_crtimes,
        out_format_template,
        name_level,
        name_overridden,
        eight_bit_output,
        log_file: log_file_for_local,
    })
}

/// Reports whether a local recording sets `CF_INC_RECURSE`.
///
/// upstream: compat.c:167-185 set_allow_inc_recurse() - recursion without
/// `--qsort` allows it, unless the receiving child deletes before or after the
/// transfer, delays updates or prunes empty directories; `--no-inc-recursive`
/// clears it outright (options.c:665).
fn local_batch_inc_recurse(
    recursive: bool,
    inc_recursive: Option<bool>,
    qsort: bool,
    delete_mode: &core::client::DeleteMode,
    delay_updates: bool,
    delay_symlinks: bool,
    prune_empty_dirs: bool,
) -> bool {
    use core::client::DeleteMode;
    recursive
        && inc_recursive != Some(false)
        && !qsort
        && !matches!(delete_mode, DeleteMode::Before | DeleteMode::After)
        && !delay_updates
        && !delay_symlinks
        && !prune_empty_dirs
}

/// Returns the explicit checksum seed to record in a batch header, or `None`
/// when the seed must be derived from time/pid.
///
/// upstream: compat.c:848-849 `if (!checksum_seed) checksum_seed = ...` - the
/// parsed `--checksum-seed=N` (options.c:913, an `int` defaulting to 0) is only
/// treated as user-supplied when it is non-zero. An explicit `--checksum-seed=0`
/// is indistinguishable from an unset seed and therefore derives a fresh one,
/// exactly like omitting the flag. `N` is already an `i32`, matching upstream's
/// `int checksum_seed` (options.c:170), so it reaches the batch header verbatim.
fn explicit_batch_seed(parsed: Option<i32>) -> Option<i32> {
    match parsed {
        Some(n) if n != 0 => Some(n),
        _ => None,
    }
}

/// Derives a checksum seed from the current time and pid.
///
/// upstream: compat.c:849 `checksum_seed = time(NULL) ^ (getpid() << 6)`.
fn derive_batch_seed() -> i32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i32;
    let pid = std::process::id() as i32;
    timestamp ^ (pid << 6)
}

/// Opens a log file for appending, creating it if it does not exist.
///
/// `--log-file` is an operator-supplied path, so on Unix it is resolved by the
/// ownership walk rather than handed to the kernel as a string: every parent
/// component is refused if it is a symlink owned by an untrusted uid, and the
/// leaf is opened `O_NOFOLLOW`. A privileged rsync appending through a planted
/// symlink writes attacker-chosen bytes into an attacker-chosen file, and the
/// parent-component case (`--log-file=/tmp/somedir/rsync.log`, where the leaf
/// does not exist yet) is not defended by `O_NOFOLLOW` alone.
///
/// upstream: `syscall.c:861` `open_no_attacker_symlinks()` - the entry point for
/// the opens that are not confined beneath a root, `--log-file` among them
/// (`syscall.c:326-327`).
///
/// upstream: log.c:260 passes `0644`, not `0666`. The difference is observable:
/// upstream additionally forces `umask(022 | orig_umask)` around the open
/// (log.c:254), so it can never create a group- or world-writable log; passing
/// `0666` here would do exactly that under a permissive umask. `0644` reaches
/// upstream's fixed point without needing the umask dance.
fn open_log_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        fast_io::operator_open_append(path, 0o644)
    }
    #[cfg(not(unix))]
    {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        options.open(path)
    }
}

#[cfg(test)]
mod tests {
    use super::{derive_batch_seed, explicit_batch_seed};

    /// An explicit non-zero `--checksum-seed=N` must be recorded in the batch
    /// header verbatim so `--read-batch` replays with the identical seed.
    /// upstream: compat.c:848-850 writes the parsed seed unchanged; io.c:2892
    /// tees that same value into the header. Regressing this (e.g. always
    /// deriving a fresh seed) makes upstream `--read-batch` compute mismatched
    /// checksums against a batch oc-rsync wrote.
    #[test]
    fn explicit_nonzero_seed_flows_through() {
        assert_eq!(explicit_batch_seed(Some(12345)), Some(12345));
    }

    /// A negative seed must reach the batch header verbatim. upstream:
    /// options.c:170 stores the seed in an `int` and io.c:2892
    /// `write_int(batch_fd, checksum_seed)` writes those same 32 bits, so a
    /// batch oc-rsync writes stays readable by upstream `--read-batch`.
    #[test]
    fn explicit_negative_seed_flows_through() {
        assert_eq!(
            explicit_batch_seed(Some(0xDEAD_BEEFu32 as i32)),
            Some(0xDEAD_BEEFu32 as i32)
        );
        assert_eq!(explicit_batch_seed(Some(-1)), Some(-1));
    }

    /// upstream: compat.c:848 `if (!checksum_seed)` treats an explicit
    /// `--checksum-seed=0` as unset, so it derives a fresh seed just like
    /// omitting the flag. Both must return `None` from the explicit-seed
    /// selector so the caller falls back to derivation.
    #[test]
    fn zero_and_unset_seed_derive() {
        assert_eq!(explicit_batch_seed(Some(0)), None);
        assert_eq!(explicit_batch_seed(None), None);
    }

    /// The derivation is `time ^ (pid << 6)`; the pid term is non-zero for any
    /// real process, so the derived seed is a defined value the header can
    /// carry. This guards the fallback path from panicking.
    #[test]
    fn derive_seed_is_defined() {
        let _ = derive_batch_seed();
    }
}
