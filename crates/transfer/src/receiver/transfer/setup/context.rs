//! The `ReceiverContext` transfer-setup entry point and its helpers.
//!
//! `setup_transfer` activates input multiplex, reads the filter list, receives
//! the (possibly incremental) file list, sanitizes paths, and builds the
//! `PipelineSetup` used by `run_pipelined` and
//! `run_pipelined_incremental`. The single-file rename and `--files-from`
//! forwarding helpers live alongside it.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use logging::debug_log;
use metadata::{ChmodModifiers, MetadataOptions};
use protocol::CompatibilityFlags;
use protocol::filters::{FilterRuleWireFormat, read_filter_list};

use filters::FilterChain;

use crate::OptionsRejected;
use crate::flist_banner::{FlistBanner, FlistSide, with_client_stream};
#[cfg(unix)]
use crate::receiver::dest_root::ModuleRoot;
use crate::receiver::dest_root::{DestRoot, EnteredRoot, Entry, Made, ensure_dest_root};
use crate::receiver::{
    PHASE1_CHECKSUM_LENGTH, PipelineSetup, ReceiverContext, dest_arg_has_trailing_slash,
};
use crate::shared::ChecksumFactory;
use crate::transfer_state::TransferPhase;

#[cfg(unix)]
use super::sandbox::{
    confinement_opted_out, open_sandbox_for_dest, open_sandbox_for_dest_anchored,
    pin_operator_destination,
};
use super::wire_filters::parse_wire_filters_for_receiver;

/// Merges the daemon module `incoming chmod` modifiers with the client
/// `--chmod` modifiers into the single list the receiver applies.
///
/// Upstream keeps both in one `chmod_modes` list: the daemon prepends its
/// module modes ahead of the client's (`clientserver.c:1344`
/// `parse_chmod(p, &chmod_modes)`), and `chmod.c:tweak_mode()` walks the list
/// in order. This mirrors that order - daemon modes first, then the client's -
/// and collapses the two `Option`s so at most one allocation is produced. On a
/// pull `daemon` is always `None`, so only the client `--chmod` survives.
fn merge_chmod(
    daemon: Option<ChmodModifiers>,
    client: Option<ChmodModifiers>,
) -> Option<ChmodModifiers> {
    match (daemon, client) {
        (Some(mut daemon), Some(client)) => {
            daemon.extend(client);
            Some(daemon)
        }
        (daemon, client) => daemon.or(client),
    }
}

impl ReceiverContext {
    /// Reports the delta-transmission status once per run, gated on
    /// `DEBUG_GTE(FLIST, 1)` (first active at `-vv`).
    ///
    /// `whole_file` is forced on for local transfers and `--whole-file`;
    /// otherwise the rolling-checksum delta path is used. A server-side
    /// generator frames the line as `MSG_INFO` so the client renders it and
    /// counts its bytes; a client-side generator emits it locally.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3300-3304` - the `DEBUG_GTE(FLIST, 1)` gate and both
    ///   message texts
    /// - `log.c:599-615` - `rwrite()` under `am_server` frames FINFO as
    ///   `MSG_INFO` instead of writing it locally
    fn emit_delta_transmission_notice<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
    ) {
        let status = if self.config.flags.whole_file {
            "disabled for local transfer or --whole-file"
        } else {
            "enabled"
        };
        if self.config.connection.client_mode {
            debug_log!(Flist, 1, "delta-transmission {}", status);
        } else if logging::debug_gte(logging::DebugFlag::Flist, 1) {
            let _ = writer.send_msg_info(format!("delta-transmission {status}\n").as_bytes());
        }
    }

    /// Common setup for all transfer modes.
    ///
    /// Activates input multiplex, reads filter list if needed, receives the
    /// initial file list, sanitizes paths, and builds the `PipelineSetup` with
    /// checksum and metadata configuration. INC_RECURSE sub-list segments are
    /// pulled on demand by the drivers rather than drained here.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1538-1539` - client receiver activates multiplex at protocol >= 23
    /// - `main.c:1330-1331` - server receiver activates multiplex at protocol >= 30
    pub(in crate::receiver) fn setup_transfer<
        R: Read,
        W: io::Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
    ) -> io::Result<(usize, PipelineSetup)> {
        reader.set_local_role(self.reader_role());
        if self.should_activate_input_multiplex() {
            reader.activate_multiplex_in_place().map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "failed to activate INPUT multiplex: {e} {}{}",
                        crate::role_trailer::error_location!(),
                        crate::role_trailer::receiver()
                    ),
                )
            })?;
        }

        let wire_rules = if self.should_read_filter_list() {
            read_filter_list(reader, self.protocol).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "failed to read filter list: {e} {}{}",
                        crate::role_trailer::error_location!(),
                        crate::role_trailer::receiver()
                    ),
                )
            })?
        } else {
            Vec::new()
        };
        if !self.config.connection.client_mode {
            // The module's rules and those of the server's argv count without
            // a received list, too: `--force` empties a directory in a file's
            // way by them (delete.c delete_dir_contents()).
            self.apply_received_filter_rules(wire_rules)?;
        } else if !self.config.connection.filter_rules.is_empty() {
            self.populate_client_filter_chains()?;
        }

        // FSM: filter list reading is complete. Advance to FileListTransfer.
        self.pipeline
            .advance_to(TransferPhase::FileListTransfer)
            .map_err(crate::fsm_error)?;

        // upstream: main.c:1341-1348 - server-receiver opened a local
        // `--files-from` file (filesfrom_fd) and now forwards its contents
        // to the sender (the client) over f_out so the sender can build the
        // file list. Upstream interleaves this with `recv_file_list` via the
        // I/O scheduler; we write the whole file out as a single push before
        // entering the flist read because oc-rsync's reader/writer streams
        // are decoupled (no select() loop fanning across them).
        self.forward_files_from_to_sender(writer)?;
        self.trace_implied_includes()?;

        // upstream: flist.c:3465-3468 recv_file_list() - the first list arrival
        // prints the file-list banner on the client's own output. Write it
        // DIRECTLY to the client stream here instead of through the deferred
        // `info_log!` event buffer: that buffer is only drained by the CLI's
        // post-run flush_diagnostics, after the per-file names, itemize rows,
        // and the summary stats have already gone straight to stdout, so a
        // buffered banner printed dead last. The per-file names take this same
        // direct stdout path (itemize.rs `emit_name_line`), so matching it keeps
        // the banner ahead of them.
        let flist_banner = self.flist_banner();
        let msgs_to_stderr = self.config.flags.msgs_to_stderr;
        with_client_stream(msgs_to_stderr, |out| {
            flist_banner.start(FlistSide::Receiver, out)
        })?;

        // INC_RECURSE sub-list segments are no longer drained here. The whole
        // list arrives in `receive_file_list` for the non-INC_RECURSE case (it
        // sets `flist_eof`); under INC_RECURSE the drivers pull segments lazily
        // via the on-demand primitives (`ensure_flat_idx` /
        // `ensure_all_segments_loaded`), mirroring upstream's generator which
        // fetches sub-lists on demand rather than up front (generator.c:3309).
        let file_count = self.receive_file_list(reader)?;
        // upstream: flist.c:3369 - finish_filelist_progress() once the
        // whole list has arrived.
        with_client_stream(msgs_to_stderr, |out| {
            flist_banner.finish(FlistSide::Receiver, file_count, out)
        })?;

        let file_count = self.vet_initial_file_list(file_count)?;
        let dest_total = self.read_ahead_lone_entry(reader, file_count)?;
        let (file_count, setup) = self.build_pipeline_setup(file_count, dest_total)?;

        // upstream: main.c:754-755 - get_local_name() returns before it enters
        // the destination under `list_only`, so do_recv() resolves both options
        // against the directory the server started in, a daemon's module root.
        let working_dir = if self.config.flags.list_only {
            self.config
                .connection
                .served_module_root()
                .unwrap_or(Path::new(""))
                .to_path_buf()
        } else {
            setup.dest_dir.clone()
        };
        self.check_server_temp_dir(writer, &working_dir)?;
        self.check_server_backup_dir(writer, &working_dir)?;
        self.open_option_dirs_literally()?;

        // upstream: main.c get_local_name() - the receiver announces the
        // directories it made for the destination right after the file list
        // arrives, before generate_files() drives the per-entry itemize rows.
        // Emit it here, after the dest-root pre-flight recorded `dest_made` and
        // before the drivers enter their transfer loops, so the notices precede
        // the per-file output on every driver (`run_pipelined`,
        // `run_pipelined_incremental`).
        self.announce_created_directory(writer, &setup.dest_dir)?;

        // upstream: main.c:1561-1563 - client_run() reaches do_recv(), and with
        // it the fork, only for a non-empty list.
        if !self.is_empty_client_flist(file_count) {
            // upstream: main.c:1373, main.c:1564 - check_alt_basis_dirs() runs
            // right after get_local_name(), so a basis named relative to a
            // destination this run created is stat'ed through that directory.
            self.warn_unusable_basis_dirs(writer)?;
            self.mark_fork();
            // upstream: generator.c:3287-3305 - generate_files() runs in the
            // child do_recv() forks, so its first lines follow the file list
            // and get_local_name().
            debug_log!(Genr, 1, "generator starting pid={}", std::process::id());
            self.emit_delta_transmission_notice(writer);
        }

        // upstream: generator.c:2071-2093 - without INC_RECURSE every entry's
        // parent directory must be in the list; checked before generating.
        self.orphan_entries = self.abort_on_entry_without_parent(&setup.dest_dir, writer)?;

        Ok((file_count, setup))
    }

    /// Checks a server receiver's `--temp-dir` and anchors a relative value at
    /// `working_dir`.
    ///
    /// upstream: main.c:1131-1166 do_recv() stats `tmpdir` after
    /// get_local_name() has chdir'd into the destination, so a relative value
    /// names a directory under the destination, except in a listing. A missing
    /// or non-directory value ends the transfer with a message the peer prints
    /// (`RERR_SYNTAX`); any other stat failure is `RERR_FILEIO`. The message
    /// names the value as given, not the anchored path. A client receiver
    /// checked its own value before connecting.
    fn check_server_temp_dir<W: crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        writer: &mut W,
        working_dir: &Path,
    ) -> io::Result<()> {
        if self.config.connection.client_mode {
            return Ok(());
        }
        let Some(shown) = self.config.temp_dir.clone() else {
            return Ok(());
        };
        // `join` keeps a rooted value as it is.
        let anchored = working_dir.join(&shown);
        let failure = match fast_io::literal_path(&anchored).and_then(std::fs::metadata) {
            Ok(meta) if meta.is_dir() => {
                self.config.temp_dir = Some(anchored);
                return Ok(());
            }
            Ok(_) => protocol::syntax_violation(format!(
                "The temp-dir is not a directory: {}",
                shown.display()
            )),
            Err(err) if err.kind() == io::ErrorKind::NotFound => protocol::syntax_violation(
                format!("The temp-dir does not exist: {}", shown.display()),
            ),
            Err(err) => {
                let strerror = logging::upstream_strerror(&err);
                io::Error::other(format!(
                    "Failed to stat temp-dir {}: {strerror}",
                    shown.display()
                ))
            }
        };
        let _ = self.emit_error_line(writer, &format!("{failure}\n"));
        Err(failure)
    }

    /// Gives `--temp-dir`, `--backup-dir` and `--partial-dir` the form that
    /// opens exactly the directory they name.
    ///
    /// A relative `--backup-dir` or `--partial-dir` stays: it is joined to the
    /// destination, which has that form already. Runs after the checks, whose
    /// messages quote the options as given.
    fn open_option_dirs_literally(&mut self) -> io::Result<()> {
        let config = &mut self.config;
        if let Some(dir) = &mut config.temp_dir {
            *dir = fast_io::literal_path(dir)?.into_owned();
        }
        if let Some(dir) = &mut config.partial_dir {
            *dir = fast_io::literal_unless_relative(dir)?.into_owned();
        }
        if let Some(dir) = &mut config.backup_dir {
            *dir = fast_io::literal_unless_relative(dir)?.into_owned();
        }
        Ok(())
    }

    /// Checks a server receiver's `--backup-dir` before any file moves.
    ///
    /// upstream: main.c:1094-1115 do_recv() - a backup directory that is not a
    /// directory ends the transfer with `RERR_SYNTAX`, any stat failure but
    /// `ENOENT` with `RERR_FILEIO`; the peer prints the message. A client
    /// receiver checked its own value before connecting.
    fn check_server_backup_dir<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        working_dir: &Path,
    ) -> io::Result<()> {
        if self.config.connection.client_mode {
            return Ok(());
        }
        let Some(backup_dir) = self.config.backup_dir.as_deref() else {
            return Ok(());
        };
        let Err(refusal) = crate::receiver::check_backup_dir(backup_dir, working_dir) else {
            return Ok(());
        };
        let failure = match refusal {
            crate::receiver::BackupDirRefusal::NotDirectory(_) => {
                protocol::syntax_violation(refusal.to_string())
            }
            crate::receiver::BackupDirRefusal::Stat(..) => io::Error::other(refusal.to_string()),
        };
        let _ = self.emit_error_line(writer, &format!("{failure}\n"));
        Err(failure)
    }

    /// Emits upstream's `created N directories for <dest>` notice for the
    /// directories `--mkpath` made, and its `created directory <dest>` notice
    /// when the receiver pre-flight-mkdir'd the destination root.
    ///
    /// `dest_dir` is the operand, or its parent once a lone entry's name is
    /// split off it, which is the name upstream's first notice shows then.
    ///
    /// Routing is delegated to [`emit_info_line`](ReceiverContext::emit_info_line):
    /// a client-mode receiver (pull) writes to its own stdout, while a
    /// server-mode receiver (the SSH/daemon side of a push) frames the line as
    /// `MSG_INFO` so the pushing client renders it - exactly as upstream's
    /// `rprintf(FINFO, ...)` routes through `rwrite()`.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:794-800` - the make_path() notice: `comma_num()`, `y`/`ies`,
    ///   and the operand less its last component or slash for a lone entry or
    ///   a trailing slash.
    /// - `main.c:882-883` - `if (INFO_GTE(NAME, 1) || stdout_format_has_i)
    ///   rprintf(FINFO, "created directory %s\n", dest_path)`. The print
    ///   precedes the `dry_run++` at `main.c:887`, so a dry run still reports
    ///   the directory it would create.
    /// - `main.c:863-864` - `*cp = '\0'` lops the operand's trailing slash
    ///   before the print, so `dest/` is reported as `dest`.
    ///
    /// The gate reads the `NAME` info category (seeded on the server receiver
    /// from the client's forwarded `-v`/`--info` by
    /// `cli::frontend::server::run`) rather than the raw verbose count, so
    /// `--info=name0` suppresses the notice even under `-v`. The itemize half of
    /// the OR is `stdout_format_has_i` (`out_format_forwards_i`): `-i` sets it
    /// via the default `"%i %n%L"` format, a custom `--out-format` carrying
    /// `%i` sets it without `-i`, and a `%i`-less `--out-format` clears it even
    /// under `-i`. The notice covers the destination root only; alt-basis dirs
    /// (`--copy-dest`/`--link-dest`/`--compare-dest`) never trigger it because
    /// `get_local_name()` only mkdir's `dest_path`.
    fn announce_created_directory<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        dest_dir: &std::path::Path,
    ) -> io::Result<()> {
        let made = self.dest_made;
        if made == Made::default() {
            return Ok(());
        }
        if !(logging::info_gte(logging::InfoFlag::Name, 1)
            || self.config.flags.info_flags.out_format_forwards_i)
        {
            return Ok(());
        }
        // A daemon receiver resolved the operand against the module root, but
        // upstream names it as the client did, relative to the module it has
        // chdir'd into (clientserver.c:rsync_module(), main.c:890), so the
        // server's own path never reaches the client.
        let dest_dir = self
            .config
            .connection
            .served_module_root()
            .and_then(|root| dest_dir.strip_prefix(root).ok())
            .unwrap_or(dest_dir);
        // upstream lops the operand's single trailing slash (main.c:850-851);
        // mirror that here so `dest/` renders as `dest`, while keeping a bare
        // separator (a root path) intact.
        let shown = self.shown(dest_dir);
        let shown = shown.to_string_lossy();
        let trimmed = shown.trim_end_matches('/');
        let trimmed = if trimmed.is_empty() {
            shown.as_ref()
        } else {
            trimmed
        };
        if made.path > 0 {
            let count = if logging::groups_counts() {
                logging::comma_num(made.path as u64)
            } else {
                made.path.to_string()
            };
            let plural = if made.path == 1 { "y" } else { "ies" };
            self.emit_info_line(
                writer,
                &format!("created {count} director{plural} for {trimmed}\n"),
            )?;
        }
        if made.root {
            self.emit_info_line(writer, &format!("created directory {trimmed}\n"))?;
        }
        Ok(())
    }

    /// Warns about each `--compare-dest` / `--copy-dest` / `--link-dest`
    /// directory that is missing or is not a directory.
    ///
    /// The basis dirs were anchored on the destination when `get_local_name()`
    /// finished, so this must follow the pre-flight mkdir: `dst/../basis` does
    /// not resolve until `dst` exists. A daemon module is skipped because it
    /// warned about its sanitized args when it resolved them.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1373`, `main.c:1564` - `check_alt_basis_dirs()` follows
    ///   `get_local_name()` in both receiver entry points.
    /// - `main.c:970-973` - the two `FWARNING` lines; the exit code is untouched.
    fn warn_unusable_basis_dirs<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
    ) -> io::Result<()> {
        if self.config.connection.daemon_module_root.is_some() {
            return Ok(());
        }
        for reference in &self.config.reference_directories {
            if let Some(warning) = engine::local_copy::anchored_basis_dir_warning(reference) {
                self.emit_warning_line(writer, &format!("{warning}\n"))?;
            }
        }
        Ok(())
    }

    /// The file-list banner this receiver prints on its own client-visible
    /// output: upstream's choice in `recv_file_list()` (flist.c:3222-3225)
    /// between `receiving file list ... done` and `receiving incremental file
    /// list`, keyed on the negotiated `CF_INC_RECURSE` bit rather than on
    /// `--recursive`.
    pub(in crate::receiver) fn flist_banner(&self) -> FlistBanner {
        let flags = &self.config.flags;
        FlistBanner::select(
            self.config.connection.client_mode,
            self.compat_flags
                .is_some_and(|f| f.contains(CompatibilityFlags::INC_RECURSE)),
            flags.recursive || flags.dirs || flags.list_only,
        )
    }

    /// Builds the [`PipelineSetup`] from the received file list.
    ///
    /// This is the reader-free tail of transfer setup: it sanitizes the file
    /// list, derives the checksum and metadata configuration, applies the
    /// single-file rename, creates and (on Unix) sandboxes the destination
    /// root, and advances the FSM into [`TransferPhase::DeltaTransfer`]. Because
    /// none of these steps touch the wire, both [`setup_transfer`](Self::setup_transfer)
    /// and its async twin call it verbatim so they produce an identical
    /// `PipelineSetup` and post-sanitize `file_count` for the same file list.
    ///
    /// `file_count` is the raw count returned by the file-list receive path
    /// (initial plus INC_RECURSE sub-lists) before sanitization.
    /// Builds the receiver's [`MetadataOptions`] from the resolved transfer
    /// config, the single source of the metadata-preservation policy applied to
    /// every file, directory, and `--backup-dir` subdirectory the receiver
    /// writes. Shared by [`build_pipeline_setup`](Self::build_pipeline_setup)
    /// and the backup-parent creation paths so a `--backup-dir` subtree inherits
    /// its source directory's attributes identically regardless of caller
    /// (upstream `copy_valid_path` -> `set_file_attrs`, backup.c:426-460).
    pub(in crate::receiver) fn build_metadata_options(&self) -> MetadataOptions {
        MetadataOptions::new()
            .preserve_permissions(self.config.flags.perms)
            // upstream: options.c:3423 packs the compact 'E' into
            // server_options only inside `else if (preserve_executability &&
            // am_sender)`, so on a pull `-E` never rides the wire to the remote
            // sender; the local client IS the receiver and applies it itself.
            // rsync.c:477-485 dest_mode() layers the source executability
            // bits onto the destination mode when `!preserve_perms`. Without
            // this the ssh/daemon pull left files at their existing mode while
            // the local copy executor honoured `-E` (local_copy metadata.rs:7).
            .preserve_executability(self.config.flags.preserve_executability)
            .preserve_times(self.config.flags.times)
            .omit_link_times(self.config.flags.omit_link_times)
            // upstream: rsync.c:759 same_mtime() -> util1.c:1867 same_time()
            // skips re-stamping an mtime already within --modify-window.
            .with_modify_window(self.config.file_selection.modify_window)
            .preserve_atimes(self.config.flags.atimes)
            .preserve_crtimes(self.config.flags.crtimes)
            .preserve_owner(self.config.flags.owner)
            .preserve_group(self.config.flags.group)
            .numeric_ids(self.config.flags.numeric_ids.maps_numeric())
            // upstream: clientserver.c:1242-1243 - `fake super = yes` on the
            // daemon module forces fake-super metadata storage on the receiver
            // (ownership and special-file metadata go to user.rsync.%stat
            // xattrs instead of being applied to inodes).
            .fake_super(self.config.fake_super)
            .super_mode(self.config.super_mode)
            // upstream: two chmod sources rewrite the destination mode on the
            // receiver, both funnelled through `chmod.c:tweak_mode()`:
            //   - daemon module `incoming chmod` (clientserver.c:rsync_module()
            //     + generator.c, `daemon_chmod_modes`), and
            //   - the client `--chmod` flag (options.c:2185 `chmod_modes`),
            //     which is never forwarded to the remote, so on a pull the
            //     local client IS the receiver and applies it itself
            //     (flist.c:1244-1245 recv_file_entry()).
            // Upstream keeps both in one list (clientserver.c:1344 prepends the
            // daemon modes ahead of `chmod_modes`); we merge here in the same
            // order and hand the result to the single chmod-application site in
            // `apply_permissions_with_chmod`. On a pull `daemon_incoming_chmod`
            // is always None, so only the client `--chmod` applies.
            .with_chmod(merge_chmod(
                self.config.daemon_incoming_chmod.clone(),
                self.config.chmod.clone(),
            ))
            .with_incoming_chmod(self.config.daemon_incoming_chmod.clone())
            // upstream: uidlist.c:recv_id_list() applies parsed --usermap /
            // --groupmap rules at file-list receive time on the receiver.
            // The daemon parsed the wire arg in `apply_long_form_args` and
            // stashed the typed mapping on `ServerConfig`; hand it to
            // `MetadataOptions` so `metadata::apply::ownership` consults it
            // when remapping uid/gid before chown. Without this the wildcard
            // spec `--groupmap=*:GID` from the client is silently dropped on
            // daemon uploads (upstream regression #829 / daemon-groupmap-wild).
            .with_user_mapping(self.config.user_mapping.clone())
            .with_group_mapping(self.config.group_mapping.clone())
            // upstream: main.c:810 change_dir(dest_path) follows the operator's
            // path once and every later name is relative to it. Without the
            // root the applier confines the whole path and refuses a symlink
            // the operator put above the destination.
            .with_destination_root(self.destination_root.clone())
    }

    /// The options for a symlink, device or special file, which the generator
    /// creates and stamps itself.
    ///
    /// They are the receiver's own options without `--chmod`. The list here
    /// merges the client's with the module's `incoming chmod`, and a device or
    /// special file needs the two apart: without `--perms` an existing entry
    /// keeps its own bits and only the module's list changes them
    /// (flist.c:1244-1245, generator.c:2375-2378, rsync.c:659-660). A symlink
    /// takes neither.
    #[cfg(any(unix, windows))]
    pub(in crate::receiver) fn non_regular_metadata_options(&self) -> MetadataOptions {
        self.build_metadata_options().with_chmod(None)
    }

    /// Collapses `..` and strips the daemon module root, yielding the name the
    /// module's filter list is written against.
    ///
    /// The daemon filter is NAME-based and anchored at the module root, so it
    /// must see the module-relative name. Upstream gets that for free:
    /// `rsync_module()` chdir's into the module (clientserver.c:956
    /// `module_chdir = normalize_path(module_dir, ..)`) long before either
    /// consumer runs, which is why upstream's own diagnostics quote
    /// `"excluded/x2.tx"` and `secret`, never an absolute path. oc instead
    /// carries these paths as `<module root>/<peer tail>` joined absolute, so an
    /// anchored rule like `/excluded/***` could never match and every rule
    /// silently passed. Stripping the module root is upstream's
    /// `p1 = curr_dir + module_dirlen` (util1.c:1599), and the basis-dir loop's
    /// own `dir = clean + module_dirlen` (main.c:1384), expressed against an
    /// owned path.
    ///
    /// The clean is upstream's own `sanitize_path(clean, dir, "/", 0,
    /// SP_DEFAULT)` (main.c:1380, options.c:2900), so `.` is dropped and every
    /// `..` collapses or is discarded at depth 0 - a relative `../excluded`
    /// is matched as `excluded`, never as a name that climbs out of the rule's
    /// reach.
    ///
    /// Two roots are stripped because a module served as `.` spells its
    /// paths two ways: option values the daemon re-rooted at the real
    /// `module_dir`, and operands joined onto the served root. A relative
    /// operand is already module-relative once cleaned.
    ///
    /// A path that does not lie under the module root is left as-is rather than
    /// guessed at: the confinement resolver refuses that shape before any data
    /// lands, so there is no path here that needs a fabricated name.
    fn daemon_filter_name(&self, path: &Path) -> PathBuf {
        let cleaned = filters::sanitize_path::sanitize_path_rooted(path, Path::new("/"), 0);
        // A basis directory has the form it is opened in, like the roots; the
        // operand and the other options are still plain.
        let cleaned = fast_io::plain_path(&cleaned);
        let connection = &self.config.connection;
        let served = connection.served_root.as_ref();
        [
            served.map(crate::config::ServedRoot::canonical),
            served.map(crate::config::ServedRoot::path),
            connection.daemon_module_root.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(|root| cleaned.strip_prefix(fast_io::plain_path(root)).ok())
        .unwrap_or(&cleaned)
        .components()
        .collect()
    }

    /// Refuses the session when the daemon module's filter list excludes one of
    /// the alternate-basis directories the client asked for.
    ///
    /// upstream: `main.c:1373-1402` - after `check_alt_basis_dirs()`, a receiver
    /// with a non-empty `daemon_filter_list` runs every `basis_dir[]` entry
    /// through `check_filter(elp, FLOG, dir, 1)` and, on a match, prints
    /// `"Your options have been rejected by the server."` and calls
    /// `exit_cleanup(RERR_SYNTAX)`.
    ///
    /// This is a *read* barrier, distinct from the destination check above:
    /// `--copy-dest`/`--link-dest` name a tree the receiver reads from, so
    /// without it a client can name an excluded directory as its basis and have
    /// the daemon copy or hard-link excluded content into a destination the
    /// client can then pull back.
    ///
    /// `is_dir` is `true` only, mirroring upstream's single
    /// `check_filter(..., 1)`, because a basis argument always names a
    /// directory. That is the one place this differs from the destination
    /// check, which cannot yet know what the dest names and so ORs both values.
    pub(in crate::receiver) fn reject_daemon_excluded_basis_dirs(&self) -> io::Result<()> {
        let Some(filters) = self.daemon_filter_set() else {
            return Ok(());
        };
        for reference in &self.config.reference_directories {
            // `path` is the directory that is opened. The daemon put it below
            // the module root, an absolute value as main.c:1368 does and a
            // relative one below the destination, so without that root it has
            // the name the rules are written for. A symlink in it is judged by
            // its own name, as every name the module's rules see.
            let name = self.daemon_filter_name(&reference.path);
            // Each parent too: a pull of `a/b/f` is refused when `/a` is
            // hidden (flist.c:575 path_is_daemon_excluded()), so the basis must
            // not give access to it either.
            let hidden = name
                .ancestors()
                .filter(|dir| !dir.as_os_str().is_empty())
                .any(|dir| !filters.allows_name(dir, true));
            if hidden {
                return Err(OptionsRejected::HiddenDirectory.into());
            }
        }
        Ok(())
    }

    /// Refuses a peer-supplied staging directory that the daemon module's own
    /// filter list excludes.
    ///
    /// upstream: `options.c:2889-2916` - with a non-empty `daemon_filter_list`
    /// and `!am_sender`, both `tmpdir` and `backup_dir` are re-sanitised against
    /// rootdir `"/"` and run through `check_filter(elp, FLOG, dir, 1)`. An empty
    /// value, or a match, jumps to `options_rejected`, which prints
    /// `"Your options have been rejected by the server."` and exits
    /// `RERR_SYNTAX`.
    ///
    /// Like the basis-directory check above, this matches the module-rooted
    /// path that is opened: `options.c:2889-2896` sanitises both options in
    /// place first (rootdir `NULL`, i.e. `module_dir`).
    ///
    /// `is_dir` is `true`, mirroring upstream's single `check_filter(..., 1)`:
    /// both options always name a directory.
    ///
    /// The empty-value arm is upstream's `if (!*backup_dir) goto
    /// options_rejected;` and deliberately tests the value as given, before any
    /// cleaning - an empty option is refused outright rather than matched.
    pub(in crate::receiver) fn reject_daemon_excluded_staging_dirs(&self) -> io::Result<()> {
        let Some(filters) = self.daemon_filter_set() else {
            return Ok(());
        };
        let staging = [
            self.config.temp_dir.as_deref(),
            self.config.backup_dir.as_deref(),
        ];
        for dir in staging.into_iter().flatten() {
            if dir.as_os_str().is_empty()
                || !filters.allows_name(&self.daemon_filter_name(dir), true)
            {
                // upstream: options.c:1377 - the refusal text carries no path;
                // the rejected option goes to the daemon's log, not the peer.
                return Err(protocol::syntax_violation(
                    "Your options have been rejected by the server.",
                ));
            }
        }
        self.reject_daemon_excluded_partial_dir()
    }
    /// Refuses a peer-supplied `--partial-dir` that the daemon module's own
    /// filter list excludes.
    ///
    /// upstream: `main.c:1390-1398` - the server receiver, inside the same
    /// `if (daemon_filter_list.head)` block that screens `basis_dir[]`, screens
    /// `partial_dir` too: re-sanitise against rootdir `"/"`, drop the
    /// module-dir prefix, then `check_filter(elp, FLOG, dir, 1)`; a match jumps
    /// to `options_rejected`.
    ///
    /// Two things about that block are load-bearing and are the reason this is
    /// a separate function rather than another entry in the staging array:
    ///
    /// - It is gated on `*partial_dir == '/'`, a path with a root. On Windows
    ///   that is not `is_absolute()`, which also asks for a drive. By the time
    ///   it runs, a rooted value has already been re-rooted at `module_dir` by
    ///   the `sanitize_path` at `main.c:1389`, so it is module-anchored, while a
    ///   relative value still names a directory beside each destination file and
    ///   is covered by the destination check instead. oc reaches the same state
    ///   through `clamp_basis_to_module` on the daemon's client-arg path, so the
    ///   same predicate selects the same values.
    /// - It matches the NAME, never the resolved path. A `--partial-dir` whose
    ///   name is not excluded stays allowed even when an in-module symlink
    ///   redirects it into an excluded directory - upstream defends a writable
    ///   module with `munge symlinks`, not with this filter. Resolving first
    ///   would refuse what upstream permits.
    ///
    /// There is deliberately no empty-value arm here. `options.c:3086-3087`
    /// normalises an empty or `"."` partial-dir to `NULL` before it can ever be
    /// forwarded, so unlike `--backup-dir` upstream has nothing to reject.
    fn reject_daemon_excluded_partial_dir(&self) -> io::Result<()> {
        let Some(filters) = self.daemon_filter_set() else {
            return Ok(());
        };
        let Some(dir) = self.config.partial_dir.as_deref() else {
            return Ok(());
        };
        if !dir.has_root() {
            return Ok(());
        }
        if filters.allows_name(&self.daemon_filter_name(dir), true) {
            return Ok(());
        }
        Err(OptionsRejected::HiddenDirectory.into())
    }
    /// Refuses a destination argument that the daemon module's own filter list
    /// excludes.
    ///
    /// upstream: `main.c:760-779` `get_local_name()` - when
    /// `daemon_filter_list.head` is set, the destination argument is checked by
    /// NAME against the daemon filter and the transfer is aborted with
    /// `RERR_FILESELECT` if it matches. The check runs before the destination
    /// is stat'ed or rewritten, which is why it sits here rather than beside
    /// the pre-flight mkdir.
    ///
    /// The match is performed on a `..`-collapsed *copy* so a `../excluded`
    /// destination is caught by name; upstream leaves the real path alone for
    /// the resolver. This is deliberately a name-based filter decision and not
    /// a confinement one: on a `path = /` module upstream's
    /// `abspath_outside_confinement` short-circuits (`rootlen <= 1`,
    /// `syscall.c:299-301`), so the module `exclude` is the *only* thing
    /// standing between a peer-supplied `..` traversal and the excluded
    /// subtree.
    ///
    /// Both `is_dir` values are tested because upstream ORs the two
    /// `check_filter()` calls: a rule written `/excluded/` only matches as a
    /// directory (`XFLG_DIR2WILD3`, `exclude.c:308-313`), while a bare
    /// `/excluded` only matches as a file.
    ///
    /// `crates/transfer` sits below `crates/core`, so `ExitCode::FileSelect`
    /// is not nameable here; `ErrorKind::PermissionDenied` is what
    /// `ExitCode::from_io_error` maps to that code.
    pub(in crate::receiver) fn reject_daemon_excluded_destination(
        &self,
        dest: &Path,
    ) -> io::Result<()> {
        let Some(filters) = self.daemon_filter_set() else {
            return Ok(());
        };
        let cleaned = self.daemon_filter_name(dest);
        // upstream: main.c:771-772 - a trailing `/` or `/.` component is
        // lopped off before matching, and a bare `.` is not checked at all.
        let cleaned = match cleaned.file_name() {
            Some(name) if name == "." => {
                cleaned.parent().map_or(cleaned.clone(), Path::to_path_buf)
            }
            _ => cleaned,
        };
        if cleaned.as_os_str().is_empty() || cleaned == Path::new(".") {
            return Ok(());
        }
        // upstream: main.c:765-773 calls check_filter() TWICE, once per
        // name_flags value, and refuses if either says excluded - the daemon
        // does not yet know whether the dest names a directory.
        //
        // `allows_name` is the predicate that mirrors check_filter() on a name
        // no traversal will revisit: `exclude = /excluded` does NOT protect
        // `excluded/x2.tx` (an anchored non-wild rule is a bare
        // `strcmp(name, pattern)`, exclude.c:1002), while `/excluded/` and
        // `/excluded/***` do, because XFLG_DIR2WILD3 (exclude.c:307-313) makes
        // both of those the subtree wildcard. Neither `allows` (all synthetic
        // descendants live, over-matching the bare form) nor
        // `allows_during_traversal` (none live, under-matching the directory
        // form) can express that split.
        if filters.allows_name(&cleaned, false) && filters.allows_name(&cleaned, true) {
            return Ok(());
        }
        // upstream: main.c:775-776 quotes the ORIGINAL argument, not the
        // collapsed copy used for matching.
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "ERROR: daemon has excluded destination \"{}\"",
                dest.display()
            ),
        ))
    }

    /// Runs the receive-side checks upstream applies to each entry of the
    /// initial list as `recv_file_list()` reads it, and returns the count of
    /// entries that survive.
    fn vet_initial_file_list(&mut self, file_count: usize) -> io::Result<usize> {
        let removed = self.sanitize_file_list();
        let file_count = file_count - removed;

        // upstream: flist.c:1385-1393 recv_file_entry() re-runs each received
        // name through the receiver's own filter list and aborts with
        // RERR_UNSUPPORTED if the sender sent a name the receiver excludes. This
        // runs after sanitize (which mirrors clean_fname) so the paths are
        // already cleaned, matching upstream's per-entry ordering.
        self.recheck_received_filter()?;

        // upstream: flist.c:1389-1393 recv_file_entry() also validates each
        // received name against the implied-include list built from the
        // client's requested source args, aborting with RERR_UNSUPPORTED if the
        // sender injected a name that was never requested (CVE-2022-29154).
        self.recheck_received_implied_includes()?;

        // upstream: flist.c:1478-1500 recv_file_entry() re-asserts
        // XMIT_NO_CONTENT_DIR|XMIT_TOP_DIR on any directory the implied-include
        // list only allows as a parent, so a sender that omits
        // XMIT_NO_CONTENT_DIR cannot make delete_in_dir() sweep the siblings of
        // a path the client merely traversed.
        self.downgrade_implied_parent_dirs()?;
        Ok(file_count)
    }

    /// Reads the one sub-list (or the end-of-list marker) that follows an
    /// initial list of exactly one entry, and returns how many entries the
    /// destination step must account for.
    ///
    /// A lone directory with contents is copied INTO the destination, a lone
    /// empty directory or file is written AS it, and only the next sub-list
    /// tells the two apart. The sender writes that sub-list before it waits
    /// for anything (flist.c:3187-3203 send_file_list() calls
    /// send_extra_file_list() for a one-entry list), so the read never waits
    /// on this side.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1558-1559`, `main.c:1355-1356` - `if (inc_recurse &&
    ///   file_total == 1) recv_additional_file_list(f_in);` on the client and
    ///   the server, before get_local_name()
    /// - `flist.c:3445-3471` - `recv_additional_file_list()`
    fn read_ahead_lone_entry<R: Read>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        file_count: usize,
    ) -> io::Result<usize> {
        use crate::receiver::ndx_stream::FlistMarkerSink;
        use protocol::codec::{NDX_FLIST_EOF, NDX_FLIST_OFFSET, NdxCodec, create_ndx_codec};

        if file_count != 1 || self.flist_eof || !FlistMarkerSink::inc_recurse(self) {
            return Ok(file_count);
        }
        let mut codec = create_ndx_codec(self.protocol.as_u8());
        let mark = FlistMarkerSink::begin_frame(self);
        let ndx = codec.read_ndx(reader)?;
        let before = self.file_list.len();
        if ndx == NDX_FLIST_EOF {
            FlistMarkerSink::set_flist_eof(self, mark);
        } else {
            let used = self.dir_flist.used();
            let dir_ndx = i64::from(NDX_FLIST_OFFSET) - i64::from(ndx);
            if dir_ndx < 0 || dir_ndx >= used as i64 {
                // upstream: flist.c:3456-3461 - exit_cleanup(RERR_PROTOCOL); the
                // receiver has not forked yet, so who_am_i() is "Receiver".
                return Err(protocol::protocol_violation(format!(
                    "[Receiver] Invalid dir index: {ndx} ({NDX_FLIST_OFFSET} - {})",
                    i64::from(NDX_FLIST_OFFSET) - used as i64 + 1
                )));
            }
            FlistMarkerSink::receive_segment(self, reader, ndx, mark)?;
        }
        self.pending_ndx_read_codec = Some(codec);
        Ok(file_count + (self.file_list.len() - before))
    }

    fn build_pipeline_setup(
        &mut self,
        file_count: usize,
        dest_total: usize,
    ) -> io::Result<(usize, PipelineSetup)> {
        let checksum_factory = ChecksumFactory::from_negotiation(
            self.negotiated_algorithms.as_ref(),
            self.protocol,
            self.checksum_seed,
            self.compat_flags.as_ref(),
        );
        let checksum_algorithm = checksum_factory.signature_algorithm();
        let checksum_length = PHASE1_CHECKSUM_LENGTH;

        let dest_arg = self.config.args.first();
        let trailing_slash = dest_arg.is_some_and(|arg| dest_arg_has_trailing_slash(arg));
        let dest = dest_arg.map_or_else(|| PathBuf::from("."), PathBuf::from);
        // upstream: main.c:749-752 get_local_name() - NS() renders a missing
        // destination as `<NULL>`.
        debug_log!(
            Recv,
            1,
            "get_local_name count={} {}",
            dest_total,
            dest_arg.map_or_else(|| "<NULL>".into(), |arg| arg.to_string_lossy())
        );

        // upstream: main.c:754-755 - get_local_name() returns before any check
        // or change_dir() of the destination in listing mode.
        let list_only = self.config.flags.list_only;
        if !list_only {
            self.reject_daemon_excluded_destination(&dest)?;
        }

        // upstream: main.c:1373-1402 - the daemon receiver vets the client's
        // alternate-basis directories against the module filter list right after
        // the destination is known, refusing the whole session if any is
        // excluded. Ordered after the destination check because upstream reaches
        // it later in the same function (get_local_name at :1361, this at :1375).
        self.reject_daemon_excluded_basis_dirs()?;
        // upstream: options.c:2889-2916 - the same daemon-filter gate also vets
        // the client's staging directories (--temp-dir, --backup-dir), refusing
        // the session when either names an excluded directory. Ordered with the
        // other two module-filter refusals so a rejected session never reaches
        // the transfer.
        self.reject_daemon_excluded_staging_dirs()?;

        // The one conversion of the destination: every name below it is joined
        // to the result. A daemon's module root has the same form already.
        let dest = fast_io::LiteralRoot::new(dest)?;

        // upstream: main.c:782-924 get_local_name() - vet the operand as given,
        // before a lone file's name is split off it below, and create the
        // destination root when the transfer is multi-file or the operand
        // carries a trailing slash. Every `--server` receiver entry reaches
        // this through `setup_transfer`, so the pre-flight runs uniformly
        // under `--copy-dest`, `--link-dest` and `--compare-dest` over remote
        // shell. No `MSG_*` frame is emitted: upstream's `do_mkdir()` acts
        // on the local filesystem directly.
        //
        // upstream: main.c:1561-1562 - `get_local_name()` lives inside the
        // non-empty-list arm of client_run(). A client handed an empty list
        // must not create the destination directory: `rsync host:/missing
        // /new/` leaves `/new/` absent. `do_server_recv()` calls
        // `get_local_name()` unconditionally (main.c:1362-1363), so the gate
        // is client-side only.
        //
        // upstream: util1.c:1485-1514 change_dir() - each change_dir#N there
        // enters through the ownership walk, so a foreign-owned symlink is
        // refused at the step that names it. The walked descriptor is pinned
        // below. The daemon server keeps its anchored arm instead.
        let first = self.file_list.first_mut();
        let lone_directory = dest_total == 1 && first.as_ref().is_some_and(|entry| entry.is_dir());
        let starts_at_root = first.is_some_and(|entry| entry.path().as_os_str() == ".");
        let entered = if self.is_empty_client_flist(file_count) || list_only {
            EnteredRoot::unentered(DestRoot::Present)
        } else {
            ensure_dest_root(
                &dest,
                dest_total,
                lone_directory,
                trailing_slash,
                self.config.flags.skip_dest_writes(),
                self.config.flags.mkpath,
                self.destination_entry(),
            )
            .map_err(|e| self.dest_root_refusal(e, dest.given(), trailing_slash))?
        };
        // upstream: main.c:878-880 - FLAG_DIR_CREATED goes on the first entry
        // only when that is the root itself, so a directory made to hold
        // `src/d` is announced but neither itemized nor counted as created.
        let dest_root = match entered.root {
            DestRoot::Created if !starts_at_root => DestRoot::Present,
            root => root,
        };

        // upstream: main.c:899-927 get_local_name() - single-file rename
        // semantics. When the transfer is exactly one entry, the operand
        // carries no trailing slash, and the destination path does not name an
        // existing directory, upstream's get_local_name()
        // returns `cp + 1` (the basename of `dest_path`) as `local_name`.
        // The receiver's recv_files() then writes the single payload to
        // `local_name` under `change_dir(parent)` instead of treating the
        // operand as a directory and joining the flist entry's name.
        //
        // Without this remap the daemon receiver treats the operand as a
        // directory: a `rsync -t legit.txt rsync://h/upload/legit.txt`
        // push lands at `mod/legit.txt/legit.txt` because dest_dir is the
        // operand and the per-entry mkdir then creates `legit.txt/` under
        // it. Mirror upstream by rewriting the lone flist entry's name to
        // the operand basename and pointing dest_dir at the parent. The
        // sandbox open below still anchors at the parent directory, so
        // SEC-1.{e..s} symlink-race defences continue to apply at the
        // same dirfd they always did.
        let dest = self.apply_single_file_rename(dest, dest_total, trailing_slash);
        let dest_dir = dest.open().to_path_buf();
        self.literal_dest = Some(dest);
        // get_local_name() above still reads the lone entry's mode
        // (main.c:840); every pass after it must see an unnamed entry as cleared.
        self.clear_unnamed_entries_from(0);
        // upstream: log.c `case 'f'` - a daemon receiver prefixes each logged
        // name with its `curr_dir` below the module root, the directory
        // get_local_name() left it in (main.c:773-912).
        if self.daemon_log_active
            && let Some(root) = self.config.connection.daemon_module_root.as_deref()
        {
            self.daemon_log_dir = dest_dir
                .strip_prefix(root)
                .unwrap_or(&dest_dir)
                .to_path_buf();
        }

        // upstream: main.c:880 - record whether the pre-flight mkdir
        // created the dest root so the root entry's itemize row can OR in
        // ITEM_IS_NEW (cd+++++++++ ./) only when it was actually created.
        self.dest_root = dest_root;
        self.dest_made = entered.made;
        // upstream: main.c:1373 - with get_local_name() done, curr_dir is
        // `dest_dir`, and check_alt_basis_dirs() rewrites a relative basis
        // onto it (main.c:955-968). A daemon module sets sanitize_paths
        // (clientserver.c:1107-1108) and keeps its basis module-relative.
        if self.config.connection.daemon_module_root.is_none() {
            let dest_dir_pending = self.config.flags.skip_dest_writes() && !dest_dir.is_dir();
            for reference in &mut self.config.reference_directories {
                *reference = reference
                    .literal()?
                    .anchored_at(&dest_dir, dest_dir_pending);
            }
        }
        // The `created directory <dest>` notice is emitted by
        // `announce_created_directory` from `setup_transfer`, where the
        // `MSG_INFO`-capable writer is in scope. Deferring it there lets a
        // server-mode (SSH/daemon) receiver forward the notice to the pushing
        // client over the multiplex stream instead of corrupting that stream
        // with a raw `println!`. See that method for the upstream citation and
        // the `INFO_GTE(NAME, 1) || stdout_format_has_i` gate.

        // The walked descriptor is pinned under the spelling every later open
        // uses, oc's form of upstream's fchdir() into it (util1.c:1507-1514):
        // a symlinked destination resolves once, in the walk, and a component
        // swapped after it cannot redirect the transfer.
        #[cfg(unix)]
        if self.config.connection.served_module_root().is_none() {
            let step = entered.step;
            pin_operator_destination(&dest_dir, entered.anchor).map_err(|cause| {
                crate::receiver::DestRootSelectError::into_io(
                    step,
                    self.get_local_name_fname(&dest_dir, false),
                    cause,
                )
            })?;
        }
        #[cfg(not(unix))]
        let _ = (entered.anchor, entered.step);
        // SEC-1.e: open the destination root as a sandboxed dirfd carrier.
        // The carrier rides through every per-entry operation so the
        // SEC-1.f-j cutover sites can replace path-based syscalls with
        // their `*at` siblings without re-walking the path through the
        // kernel. This PR only threads the carrier; no syscalls are
        // migrated, so a failed open is non-fatal (a brand-new
        // destination root may not exist yet, and the existing
        // path-based fall-backs cover that case today).
        //
        // Only the daemon SERVER confines its destination. `dest_dir` is
        // `module_root.join(peer_tail)` there (see
        // `open_sandbox_for_dest_anchored`), and the two halves are not
        // equally trusted: the operator authored the root, the client sent
        // the tail. Opening the fused string under one resolve policy made
        // an operator's own symlinked module root - `path = /srv/...` where
        // `/srv` is a link - refuse every transfer, because the policy that
        // belongs to the tail was being applied to the root as well.
        //
        // upstream: clientserver.c:1133 - `use_secure_symlinks = am_daemon &&
        // (!am_chrooted || module_dirlen)` gates the do_*_at wrappers in
        // syscall.c. `am_daemon` is the serving process only, so the client
        // half of an `rsync://` pull, an SSH server receiver and a local
        // receiver are all unconfined here and take the plain-open arm of
        // `secure_basis_open()` (receiver.c:186). Reading
        // `is_daemon_connection` instead - it is set on BOTH ends of an
        // `rsync://` transfer - made oc refuse an ordinary symlinked
        // destination on a daemon pull that upstream accepts.
        //
        // Both arms decline the sandbox outright when the session opted out of
        // symlink confinement; each owns that test (see `sandbox.rs`), mirroring
        // upstream's `secure_relpath_active()` short-circuit.
        #[cfg(unix)]
        let sandbox = match self.config.connection.served_module_root() {
            Some(module_root) => open_sandbox_for_dest_anchored(module_root, &dest_dir)?,
            None => open_sandbox_for_dest(&dest_dir),
        };
        // The destination root is entered once and every entry's parent is
        // resolved beneath it; its own attributes go through its descriptor.
        // A daemon's operator named only the module, so the peer's remainder
        // is entered beneath the module root.
        // upstream: util1.c change_dir(), clientserver.c:1099
        let destination_root = match self.config.connection.served_module_root() {
            Some(module_root) => {
                metadata::DestinationRoot::served(dest_dir.clone(), module_root.to_path_buf())
            }
            None => metadata::DestinationRoot::new(dest_dir.clone()),
        };
        // The metadata applier and the sandbox resolve the same parents beneath
        // the same root; one held parent serves both, as upstream's single
        // held_dfd_for() slot does (syscall.c:4416-4433).
        #[cfg(unix)]
        let destination_root = match &sandbox {
            Some(sandbox) => destination_root.sharing_held(sandbox.held_dir()),
            None => destination_root,
        };
        self.destination_root = Some(Arc::new(destination_root));
        let metadata_opts = self.build_metadata_options();

        if self.config.connection.iconv.is_some() {
            let names = self.wire_names(Some(&dest_dir));
            if let Some(reader) = &mut self.flist_reader_cache {
                reader.set_full_fname(names);
            }
        }

        let acl_cache = if self.config.flags.acls {
            self.flist_reader_cache
                .as_ref()
                .map(|r| Arc::new(std::sync::RwLock::new(r.acl_cache().clone())))
        } else {
            None
        };
        self.live_acl_cache.clone_from(&acl_cache);

        // upstream: uidlist.c:518-519 match_acl_ids() - build the cross-host id
        // remapper for named ACL entries from the received uid/gid id-lists plus
        // `--usermap`/`--groupmap`, snapshotted so it can ride the Arc onto the
        // disk-commit thread that applies cached ACLs.
        let acl_id_map = if self.config.flags.acls {
            Some(Arc::new(self.build_acl_id_mapper()))
        } else {
            None
        };

        // FSM: file list received and sanitized. Advance to DeltaTransfer.
        self.pipeline
            .advance_to(TransferPhase::DeltaTransfer)
            .map_err(crate::fsm_error)?;

        Ok((
            file_count,
            PipelineSetup {
                dest_dir,
                metadata_opts,
                checksum_length,
                checksum_algorithm,
                acl_cache,
                acl_id_map,
                #[cfg(unix)]
                sandbox,
            },
        ))
    }

    /// Combines the received wire filter rules with any daemon filter rules and
    /// compiles them into the receiver's per-directory [`FilterChain`].
    ///
    /// This is the reader-free tail of the filter-list read: it takes the
    /// already-decoded `wire_rules` (read by [`read_filter_list`]) and produces
    /// the `filter_chain`.
    ///
    /// upstream: clientserver.c:rsync_module() - daemon_filter_list is applied
    /// on top of client filters. Daemon rules take precedence (prepended).
    pub(in crate::receiver) fn apply_received_filter_rules(
        &mut self,
        wire_rules: Vec<FilterRuleWireFormat>,
    ) -> io::Result<()> {
        // upstream: options.c:1879-1915 - rules the client passed in the
        // server argv (via `-M`) sit in `filter_list` ahead of these.
        let combined = self.config.server_filter_rules(wire_rules);

        // Compile the combined rules into the receiver's filter chains.
        // upstream: generator.c:delete_in_dir() - is_excluded() before deletion
        if !combined.is_empty() {
            self.compile_receiver_filter_chains(&combined)?;
        }
        Ok(())
    }

    /// Populates the client-receiver's filter chains from its own CLI
    /// `--filter`/`--exclude`/`--include` rules on a local-client pull, where
    /// the wire filter list is never received
    /// (`should_read_filter_list()` is false in client mode).
    ///
    /// A server-receiver reads its rules off the wire and compiles them in
    /// [`apply_received_filter_rules`](Self::apply_received_filter_rules); the
    /// client-receiver has no wire list and keeps its rules in
    /// `config.connection.filter_rules`. Both funnel through the same
    /// [`compile_receiver_filter_chains`](Self::compile_receiver_filter_chains)
    /// so the receiver holds an identical `filter_chain` +
    /// `deletion_filter_chain` regardless of transfer role.
    pub(in crate::receiver) fn populate_client_filter_chains(&mut self) -> io::Result<()> {
        let rules = self.config.connection.filter_rules.clone();
        self.compile_receiver_filter_chains(&rules)
    }

    /// Installs the daemon module's own rules as the merge-file open gate.
    ///
    /// No-op outside a daemon server or when the module carries no rules.
    /// The module root is recorded so each merge file is judged by its
    /// module-relative path, whichever module subdirectory the client pushed
    /// into.
    ///
    /// # Upstream Reference
    ///
    /// - `exclude.c:1653-1674` - `check_filter(&daemon_filter_list, ...)` on
    ///   the merge file's path with `module_dirlen` stripped, before the open.
    fn install_daemon_merge_gate(&self, chain: &mut FilterChain) -> io::Result<()> {
        let daemon_rules = &self.config.daemon_filter_rules;
        if daemon_rules.is_empty() {
            return Ok(());
        }
        let (gate, _merge_configs) = parse_wire_filters_for_receiver(daemon_rules)?;
        chain.set_daemon_filter_gate(gate);
        if let Some(root) = self.config.connection.daemon_module_root.as_deref() {
            chain.set_daemon_gate_root(root);
        }
        Ok(())
    }
    /// Compiles the receiver's own filter rules into both the transfer-facing
    /// `filter_chain` (consulted by the `--prune-empty-dirs` pass) and the
    /// dedicated `deletion_filter_chain` (consulted by the `--delete` pass, with
    /// `--delete-excluded` folded in).
    ///
    /// This is the single population path shared by a server-receiver (whose
    /// `rules` are the wire list its client transmitted, prepended with any
    /// daemon rules) and a local-client pull (whose `rules` are its own CLI
    /// filter rules). On either side these are the same single rule list, so
    /// keeping one compilation site means the client's `-f`/`--exclude`/
    /// `--include` reach every receiver decision point exactly as a server's
    /// wire rules do - including `--prune-empty-dirs`, which reads
    /// `filter_chain` and previously saw an empty chain in client mode.
    ///
    /// # Upstream Reference
    ///
    /// - `exclude.c:recv_filter_list()` parses every rule into the single
    ///   `filter_list` that both `generator.c:delete_in_dir()` (the `--delete`
    ///   pass) and `flist.c:3769` (`is_excluded()` in the `--prune-empty-dirs`
    ///   pass) consult. The client parses its argv rules into that same list at
    ///   startup (`exclude.c:parse_filter_str`), so its own rules reach both
    ///   decision points unchanged. `deletion_filter_chain` is cloned from
    ///   `filter_chain` and folds in `--delete-excluded` (exclude.c:2004) so the
    ///   per-directory merge reload in `delete_extraneous_files` keeps the same
    ///   global rules and dir-merge configs while `--prune-empty-dirs` stays
    ///   unperturbed.
    fn compile_receiver_filter_chains(&mut self, rules: &[FilterRuleWireFormat]) -> io::Result<()> {
        let (filter_set, merge_configs) = parse_wire_filters_for_receiver(rules).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "filter error: {e} {}{}",
                    crate::role_trailer::error_location!(),
                    crate::role_trailer::receiver()
                ),
            )
        })?;
        let mut chain = FilterChain::new(filter_set)
            .with_cvs_session(self.config.connection.cvs_session.clone());
        for config in merge_configs {
            chain.add_merge_config(config);
        }
        // upstream: exclude.c:1653-1674 parse_filter_file() - every merge-file
        // open, including a dir-merge file the client named, is checked
        // against `daemon_filter_list` on the receiving side too; a hidden file
        // is treated as non-existent. The gate is the module's rules ALONE, and
        // `deletion_filter_chain` below inherits it through the clone.
        self.install_daemon_merge_gate(&mut chain)?;
        if let Some(root) = self.config.connection.daemon_module_root.as_deref() {
            chain.set_module_root(root);
        }
        self.filter_chain = chain;
        self.deletion_filter_chain = self
            .filter_chain
            .clone()
            .with_delete_excluded(self.config.deletion.delete_excluded);
        logging::debug_log!(
            Del,
            2,
            "receiver filter chains built: delete_excluded={} merge_configs_active={}",
            self.config.deletion.delete_excluded,
            self.deletion_filter_chain.has_per_dir_merge()
        );
        Ok(())
    }

    /// How this receiver enters its destination.
    ///
    /// upstream: util1.c:1473-1568 change_dir() - a non-daemon receiver walks
    /// unless `--insecure-links` restores the plain chdir. A daemon serving an
    /// module no chroot guards (unchrooted, or the inner path of a `/./`
    /// chroot) is in the module root already (clientserver.c:1099) and enters
    /// the client's destination beneath it through the confined walk unless
    /// `insecure links = yes`; a module chrooted at its root takes the plain
    /// chdir.
    fn destination_entry(&self) -> Entry {
        #[cfg(unix)]
        if !confinement_opted_out() {
            let connection = &self.config.connection;
            return match (
                connection.served_module_root(),
                connection.served_root.as_ref(),
            ) {
                (None, _) => Entry::Walked,
                (Some(_), Some(served)) => served.fd().map_or(Entry::Searched, |fd| {
                    Entry::Confined(ModuleRoot::new(
                        std::sync::Arc::clone(fd),
                        served.path().to_path_buf(),
                    ))
                }),
                (Some(_), None) => Entry::Searched,
            };
        }
        Entry::Searched
    }

    /// Renders `path` for a get_local_name() line the way upstream's
    /// `full_fname()` does, with `slash` restoring the operand's trailing
    /// slash.
    ///
    /// Every get_local_name() refusal names its path through here, so the
    /// plain and the daemon `"..." (in MODULE)` forms are decided once.
    /// full_fname() renders the components, which drop a trailing slash; it
    /// goes back inside the closing quote, which the module suffix follows.
    fn get_local_name_fname(&self, path: &Path, slash: bool) -> String {
        let mut fname = self.full_fname(path.components().as_path(), None);
        if slash
            && let Some(quote) = fname.rfind('"')
            && !fname[..quote].ends_with('/')
        {
            fname.insert(quote, '/');
        }
        fname
    }

    /// Renders a destination-root pre-flight refusal the way upstream's
    /// get_local_name() prints it.
    ///
    /// `dest_dir` is the operand, which upstream's `full_fname()` names; a
    /// change_dir#3 refusal names the parent it could not enter.
    fn dest_root_refusal(
        &self,
        error: io::Error,
        dest_dir: &Path,
        trailing_slash: bool,
    ) -> io::Error {
        use crate::receiver::{DestRootFailure, DestRootSelectError, SelectStep};
        match crate::receiver::dest_root_failure(error) {
            // upstream: main.c:847-852 - the stat comes before the slash is
            // lopped, so full_fname() shows it.
            Ok(DestRootFailure::Stat(cause)) => DestRootSelectError::into_io(
                SelectStep::Stat,
                self.get_local_name_fname(dest_dir, trailing_slash),
                cause,
            ),
            // upstream: main.c:789-794 reports a make_path() failure before
            // the slash is lopped; main.c:863-875 lops it before do_mkdir().
            // A server receiver gets here too: its change_dir#4 is into the
            // `.` operand the client sends ahead of the destination
            // (main.c:1319-1327, options.c server_options()), and
            // do_server_recv() then calls get_local_name() (main.c:1362).
            Ok(DestRootFailure::Mkdir { cause, slash_kept }) => {
                crate::receiver::DestRootMkdirError::into_io(
                    self.get_local_name_fname(dest_dir, slash_kept && trailing_slash),
                    cause,
                )
            }
            // upstream: main.c:808-813 - the slash is still on dest_path, so
            // full_fname() shows it.
            Ok(DestRootFailure::ChangeDir1(cause)) => DestRootSelectError::into_io(
                SelectStep::ChangeDir1,
                self.get_local_name_fname(dest_dir, trailing_slash),
                cause,
            ),
            // upstream: main.c:863-864 lops the slash before the mkdir, so
            // change_dir#2 (main.c:890-894) names the directory without it.
            Ok(DestRootFailure::ChangeDir2(cause)) => DestRootSelectError::into_io(
                SelectStep::ChangeDir2,
                self.get_local_name_fname(dest_dir, false),
                cause,
            ),
            // upstream: main.c:919-923 - change_dir#3 names the parent, whose
            // slash was lopped at :913.
            Ok(DestRootFailure::ChangeDir3 { cause, parent }) => DestRootSelectError::into_io(
                SelectStep::ChangeDir3,
                self.get_local_name_fname(&parent, false),
                cause,
            ),
            // The refusal is already the line upstream prints.
            Err(e) if engine::local_copy::DestinationConflict::of(&e).is_some() => e,
            Err(e) => io::Error::new(
                e.kind(),
                format!(
                    "failed to create destination root {}: {} {}{}",
                    dest_dir.display(),
                    logging::upstream_errno_text(&e),
                    crate::role_trailer::error_location!(),
                    crate::role_trailer::receiver()
                ),
            ),
        }
    }

    /// Applies upstream's `get_local_name()` single-file rename semantics.
    ///
    /// When the transfer carries exactly one flist entry - a non-directory, or
    /// a directory whose first sub-list is empty - the operand has no trailing
    /// slash, and the destination does not already name a directory,
    /// upstream's `get_local_name()` returns the operand
    /// basename as the receiver's `local_name`. `recv_files()` then writes
    /// the lone payload to that basename under `change_dir(parent)`,
    /// instead of treating the operand as a destination directory and
    /// joining the flist entry's name.
    ///
    /// oc-rsync does not chdir per connection; instead this helper rewrites
    /// the single flist entry's name in place to match the operand
    /// basename and points `dest_dir` at the operand's parent. Every
    /// downstream `dest_dir.join(entry.path())` then resolves to the
    /// operand path the client requested.
    ///
    /// An empty list takes the same branch with no entry to rename: upstream
    /// enters the operand's parent, dry run or not, and neither creates nor
    /// looks into the operand. A client handed an empty list ends before the
    /// result is used (`main.c:1561`).
    ///
    /// Behaviour is unchanged when:
    ///
    /// - `file_count > 1` (multi-file transfer goes into a directory).
    /// - `trailing_slash` (caller asked for directory semantics).
    /// - Listing mode, where get_local_name() returns first (main.c:754).
    /// - The operand already exists as a directory (treat as directory).
    /// - The operand has no parent component (`legit.txt`, dest stays `.`).
    ///
    /// # Security
    ///
    /// Pointing `dest_dir` at the parent of a daemon module-resolved
    /// operand keeps every SEC-1.{e..s} guard intact: the sandbox open
    /// below anchors at the new `dest_dir` (which is still under the
    /// module path), per-entry `openat2` opens still refuse symlinks at
    /// the leaf, and the operand basename is a single path component so
    /// it cannot traverse out of the sandbox. The bare-do-open symlink-
    /// race attack scenarios continue to be rejected because they target
    /// path operations against an attacker-planted parent symlink
    /// (`cd -> /outside`): that symlink lives under the module root and
    /// the sandbox open of the new `dest_dir` still resolves through it
    /// under `RESOLVE_NO_SYMLINKS`.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:872-899` - `get_local_name()` rename branch
    /// - `receiver.c:767` - `fname = local_name ? local_name : f_name(...)`
    fn apply_single_file_rename(
        &mut self,
        dest: fast_io::LiteralRoot,
        file_count: usize,
        trailing_slash: bool,
    ) -> fast_io::LiteralRoot {
        use std::path::Path;

        if file_count > 1 || trailing_slash {
            return dest;
        }
        if self.config.flags.list_only {
            return dest;
        }
        // An existing directory at the operand keeps the directory branch
        // (mirrors upstream's `S_ISDIR(st.st_mode)` path in
        // `get_local_name()`). `metadata()` follows symlinks, matching
        // upstream's `do_stat()`.
        if dest.open().metadata().is_ok_and(|m| m.is_dir()) {
            return dest;
        }
        let Some(target_basename) = dest.open().file_name().map(std::ffi::OsString::from) else {
            return dest;
        };
        // Belt-and-suspenders: never let the rewritten basename escape its
        // parent. `file_name()` already strips separators, but a defensive
        // single-component check makes the invariant explicit alongside
        // the SEC-1 sandbox guard.
        let basename_path = Path::new(&target_basename);
        if basename_path.components().count() != 1 {
            return dest;
        }
        // An entry whose name was emptied stays inactive (generator.c:3343), so
        // it is not given the operand's name.
        if let Some(entry) = self.file_list.first_mut().filter(|entry| entry.is_active()) {
            let listed = entry.path().clone();
            let local = PathBuf::from(&target_basename);
            // upstream: main.c:899-927 - a lone directory is written under the
            // operand's last component like a lone file; recv_generator()
            // creates it there with the entry's mode.
            if entry.is_dir() {
                self.dir_flist.rename(&listed, &local);
            }
            entry.set_name(local);
            self.single_file_renamed_from = Some(listed);
        }
        // A bare name (`legit.txt`) has no parent component: dest is the cwd.
        dest.parent()
    }

    /// Builds the cross-host ACL id remapper from the received id-lists.
    ///
    /// Snapshots the resolved remote->local uid/gid maps and, on Unix, the
    /// parsed `--usermap`/`--groupmap` rules so named ACL entries are remapped
    /// exactly like file owners.
    ///
    /// upstream: uidlist.c:519 + acls.c:1430-1452 - `match_acl_ids()`.
    #[cfg(unix)]
    pub(in crate::receiver) fn build_acl_id_mapper(&self) -> metadata::AclIdMapper {
        metadata::AclIdMapper::new(
            self.uid_list.resolved_map(),
            self.gid_list.resolved_map(),
            self.config.user_mapping.clone(),
            self.config.group_mapping.clone(),
            self.config.flags.numeric_ids.maps_numeric(),
        )
        .with_names(
            self.uid_list.names_snapshot(),
            self.gid_list.names_snapshot(),
        )
        .with_numeric_scope(
            self.compat_flags
                .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE)),
            self.config.am_root().is_set(),
        )
    }

    /// Builds the cross-host ACL id remapper (non-Unix: no `--usermap`).
    #[cfg(not(unix))]
    pub(in crate::receiver) fn build_acl_id_mapper(&self) -> metadata::AclIdMapper {
        metadata::AclIdMapper::new(
            self.uid_list.resolved_map(),
            self.gid_list.resolved_map(),
            self.config.flags.numeric_ids.maps_numeric(),
        )
    }

    /// Forwards a server-receiver-side `--files-from=<localpath>` file to the
    /// sender (peer) over the protocol writer.
    ///
    /// Upstream's `main.c:1341-1348` server-receiver opens `filesfrom_fd`
    /// locally and registers it with `start_filesfrom_forwarding`. The I/O
    /// scheduler then interleaves writes to `f_out` (toward the sender) with
    /// reads from `f_in` (the incoming flist). The sender's `send_file_list`
    /// reads its `filesfrom_fd = f_in` to discover filenames.
    ///
    /// This is only triggered when:
    /// - we are server-side (`!client_mode`), and
    /// - `files_from_path` is set to a real local path (not `-`, which means
    ///   the *client* is forwarding stdin into us).
    ///
    /// Without this push the upstream client (sender) blocks forever on
    /// `recv_files_from`, causing the upstream testsuite `files-from` 4th
    /// invocation to hang at "building file list ...".
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1341-1348` - `start_filesfrom_forwarding(filesfrom_fd)`
    /// - `io.c:472-582` - `forward_filesfrom_data()` core loop
    /// - `options.c:3721-3733` - server-side `--files-from <path>` arg form
    fn forward_files_from_to_sender<W: io::Write + crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
    ) -> io::Result<()> {
        if self.config.connection.client_mode {
            return Ok(());
        }
        let path = match &self.config.file_selection.files_from_path {
            Some(path) if path != "-" => path,
            _ => return Ok(()),
        };

        // upstream: options.c:3184 open_no_attacker_symlinks(files_from, O_RDONLY|O_BINARY, 0).
        let file = std::fs::File::open(path).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "failed to open files-from file {path}: {} {}{}",
                    logging::upstream_strerror(&err),
                    crate::role_trailer::error_location!(),
                    crate::role_trailer::receiver()
                ),
            )
        })?;
        let mut reader = io::BufReader::new(file);

        // upstream: io.c:501 forward_filesfrom_data() preserves --from0
        // semantics for already-NUL-delimited inputs. Use the same gating
        // here so a `--from0 --files-from /path` push round-trips cleanly.
        //
        // Stage into an in-memory buffer first because `writer: &mut W` is
        // unsized when W is `?Sized` and `protocol::forward_files_from`
        // requires a sized writer. The buffered approach also matches
        // upstream's `iobuf.out` enqueue model: the receiver hands the
        // whole filesfrom payload to the outgoing socket buffer, and the
        // kernel drains it while `recv_file_list` reads back from f_in.
        let from0 = self.config.file_selection.from0;
        let mut staged = Vec::with_capacity(4096);
        // upstream: compat.c:841 - `filesfrom_convert = !filesfrom_host &&
        // ic_recv != -1` under protect_args, so io.c:521 converts each name
        // with ic_send before it is forwarded.
        let iconv = self.config.connection.files_from_converter();
        protocol::forward_files_from(&mut reader, &mut staged, from0, iconv)?;

        // upstream: io.c:1494-1499 start_filesfrom_forwarding - below protocol 31 the
        // names are forwarded un-multiplexed (MPLX_TO_BUFFERED), so on a
        // multiplexed server stream we bypass MSG_DATA framing to match the
        // wire a real upstream sender expects; at protocol >= 31 they stay
        // framed like any other multiplexed write.
        if self.protocol.forwards_files_from_unmultiplexed() && writer.is_output_multiplexed() {
            writer.write_files_from_unframed(&staged)?;
        } else {
            writer.write_all(&staged)?;
        }
        writer.flush()?;

        debug_log!(
            Flist,
            1,
            "forwarded local --files-from '{path}' to peer sender"
        );

        Ok(())
    }
}

#[cfg(all(test, unix))]
mod merge_chmod_tests {
    use super::merge_chmod;
    use metadata::ChmodModifiers;

    /// On a pull `daemon_incoming_chmod` is always None, so only the client
    /// `--chmod` survives the merge - the exact case the remote pull receivers
    /// rely on to force the destination mode.
    #[test]
    fn client_only_survives() {
        let client = ChmodModifiers::parse("F640").expect("parse");
        let merged = merge_chmod(None, Some(client)).expect("some");
        assert_eq!(merged.apply(0o600, false) & 0o777, 0o640);
    }

    /// With no chmod on either side the merge yields None so the receiver leaves
    /// the transferred mode untouched.
    #[test]
    fn both_none_is_none() {
        assert!(merge_chmod(None, None).is_none());
    }

    /// When both sources are present the daemon modes apply first and the client
    /// modes second, mirroring upstream's single `chmod_modes` list
    /// (clientserver.c:1344 prepends the daemon modes). The client's `F640` OR
    /// clause runs last, so it wins over the daemon's earlier `Fg-r` AND.
    #[test]
    fn daemon_and_client_both_apply_in_order() {
        let daemon = ChmodModifiers::parse("Fg-r").expect("parse");
        let client = ChmodModifiers::parse("F640").expect("parse");
        let merged = merge_chmod(Some(daemon), Some(client)).expect("some");
        assert_eq!(merged.apply(0o600, false) & 0o777, 0o640);
    }
}

/// A remote push creates the destination root on the server-mode receiver, and
/// upstream reports it with `created directory <dest>` via `rprintf(FINFO, ...)`
/// (main.c:874-875). These tests pin that the server receiver frames the notice
/// as `MSG_INFO` (so the pushing client renders it) exactly when upstream's
/// `INFO_GTE(NAME, 1) || stdout_format_has_i` gate is satisfied, and stays
/// silent otherwise.
#[cfg(test)]
mod created_directory_notice_tests {
    use std::io;
    use std::path::Path;

    use logging::{InfoFlag, VerbosityConfig};
    use protocol::ProtocolVersion;

    use crate::config::ServerConfig;
    use crate::flags::ParsedServerFlags;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::role::ServerRole;

    /// Captures the `MSG_INFO` frames a server-mode receiver emits, standing in
    /// for the pushing client's multiplex reader.
    #[derive(Default)]
    struct CaptureWriter {
        info: Vec<String>,
    }

    impl io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl crate::writer::MsgInfoSender for CaptureWriter {
        fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
            self.info.push(String::from_utf8_lossy(data).into_owned());
            Ok(())
        }
    }

    fn handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// Builds a server-mode (push) receiver whose pre-flight mkdir created the
    /// destination root, with an optional `%i`-bearing out-format.
    fn server_ctx(created: bool, out_format_forwards_i: bool) -> ReceiverContext {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flags: ParsedServerFlags::default(),
            ..Default::default()
        };
        config.flags.info_flags.out_format_forwards_i = out_format_forwards_i;
        // Server-mode receiver: the notice must route through MSG_INFO, not the
        // shared stdout stream.
        config.connection.client_mode = false;

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.dest_made.root = created;
        ctx
    }

    fn run(ctx: &ReceiverContext, dest: &str) -> Vec<String> {
        let mut writer = CaptureWriter::default();
        ctx.announce_created_directory(&mut writer, Path::new(dest))
            .expect("announce");
        writer.info
    }

    /// upstream: main.c:794-800 - make_path()'s count comes first, with
    /// `y`/`ies`, under the operand less its trailing slash.
    #[test]
    fn made_parents_are_announced_before_the_root() {
        let mut ctx = server_ctx(true, true);
        ctx.dest_made.path = 3;
        assert_eq!(
            run(&ctx, "a/b/new/"),
            [
                "created 3 directories for a/b/new\n",
                "created directory a/b/new\n"
            ]
        );
        let mut ctx = server_ctx(false, true);
        ctx.dest_made.path = 1;
        assert_eq!(run(&ctx, "d"), ["created 1 directory for d\n"]);
        let mut silent = server_ctx(true, false);
        silent.dest_made.path = 3;
        assert!(run(&silent, "a/b/new").is_empty());
    }

    /// upstream: main.c:882-883 - `-v` raises `INFO_NAME` to 1, so a push that
    /// created the dest root reports `created directory <dest>` as a `MSG_INFO`
    /// frame. The trailing slash of the `dest/` operand is lopped
    /// (main.c:863-864), so `dst/` renders as `dst`.
    #[test]
    fn push_dash_v_reports_created_directory_via_msg_info() {
        logging::init(VerbosityConfig::from_verbose_level(1));
        let ctx = server_ctx(true, false);
        assert_eq!(
            run(&ctx, "dst/"),
            vec!["created directory dst\n".to_string()]
        );
    }

    /// upstream: main.c:882 - without `-v` and without `%i` in the
    /// out-format, `INFO_GTE(NAME, 1) || stdout_format_has_i` is false, so the
    /// notice is suppressed even though the dest root was created.
    #[test]
    fn push_without_name_or_itemize_stays_silent() {
        logging::init(VerbosityConfig::from_verbose_level(0));
        let ctx = server_ctx(true, false);
        assert!(run(&ctx, "dst/").is_empty());
    }

    /// upstream: main.c:882 - the `stdout_format_has_i` half of the OR fires
    /// the notice under a `%i`-bearing out-format even without `-v`.
    #[test]
    fn push_with_itemize_reports_even_without_verbose() {
        logging::init(VerbosityConfig::from_verbose_level(0));
        let ctx = server_ctx(true, true);
        assert_eq!(
            run(&ctx, "dst"),
            vec!["created directory dst\n".to_string()]
        );
    }

    /// upstream: main.c:882 - `--info=name0` drops `INFO_NAME` to 0 even
    /// under `-v`, suppressing the notice, matching the local-copy gate.
    #[test]
    fn push_info_name0_suppresses_notice_under_verbose() {
        let mut cfg = VerbosityConfig::from_verbose_level(1);
        cfg.info.set(InfoFlag::Name, 0);
        logging::init(cfg);
        let ctx = server_ctx(true, false);
        assert!(run(&ctx, "dst/").is_empty());
    }

    /// When the dest root already existed, upstream never reaches the mkdir
    /// branch, so no notice is emitted regardless of verbosity.
    #[test]
    fn preexisting_dest_root_emits_nothing() {
        logging::init(VerbosityConfig::from_verbose_level(1));
        let ctx = server_ctx(false, false);
        assert!(run(&ctx, "dst/").is_empty());
    }
}

/// The receiver warns about an unusable `--link-dest` / `--copy-dest` /
/// `--compare-dest` directory only from inside the destination it entered.
///
/// upstream: main.c:1373, main.c:1564 - `check_alt_basis_dirs()` follows
/// `get_local_name()`, so `--link-dest=../basis` beside a destination that this
/// run creates is found and nothing is printed.
#[cfg(all(test, unix))]
mod basis_dir_warning_tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use protocol::ProtocolVersion;

    use crate::config::{ReferenceDirectory, ReferenceDirectoryKind, ServerConfig};
    use crate::flags::ParsedServerFlags;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::role::ServerRole;

    /// Captures the `MSG_WARNING` frames a server-mode receiver emits.
    #[derive(Default)]
    struct CaptureWriter {
        warnings: Vec<String>,
    }

    impl io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl crate::writer::MsgInfoSender for CaptureWriter {
        fn send_msg_info(&mut self, _data: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn send_msg_warning(&mut self, data: &[u8]) -> io::Result<()> {
            self.warnings
                .push(String::from_utf8_lossy(data).into_owned());
            Ok(())
        }
    }

    /// The frames a server-mode (push) receiver sends for `--link-dest=<basis>`
    /// once `get_local_name()` left it in `dest_dir`.
    fn warnings(dest_dir: &Path, basis: &str, module_root: Option<PathBuf>) -> Vec<String> {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flags: ParsedServerFlags::default(),
            ..Default::default()
        };
        config.connection.client_mode = false;
        config.connection.daemon_module_root = module_root;
        let basis = ReferenceDirectory::new(ReferenceDirectoryKind::Link, basis);
        config.reference_directories = vec![basis.anchored_at(dest_dir, false)];

        let hs = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let ctx = ReceiverContext::new_for_test(&hs, config);
        let mut writer = CaptureWriter::default();
        ctx.warn_unusable_basis_dirs(&mut writer).expect("warn");
        writer.warnings
    }

    /// The options are plain when the module's rules judge them, and the module
    /// root is literal. A name that kept the root would match no rule.
    #[cfg(windows)]
    #[test]
    fn a_plain_option_directory_is_judged_below_a_literal_module_root() {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            ..Default::default()
        };
        config.connection.daemon_module_root = Some(PathBuf::from(r"\\?\C:\srv\mod."));
        let hs = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let ctx = ReceiverContext::new_for_test(&hs, config);
        for spelling in [r"C:\srv\mod.\tmp", r"\\?\C:\srv\mod.\tmp"] {
            assert_eq!(
                ctx.daemon_filter_name(Path::new(spelling)),
                Path::new("tmp"),
                "{spelling}"
            );
        }
    }

    /// The fixture of the report: `basis` beside a `dst` that does not exist
    /// yet. Checked before the mkdir the path through `dst` cannot resolve and
    /// the receiver would claim the basis is missing; checked after it, where
    /// upstream checks, the basis is found.
    #[test]
    fn a_sibling_basis_is_found_once_the_destination_was_created() {
        let temp = test_support::create_tempdir();
        fs::create_dir(temp.path().join("basis")).expect("basis");
        let dest_dir = temp.path().join("dst");

        assert_eq!(
            warnings(&dest_dir, "../basis", None),
            vec![format!(
                "--link-dest arg does not exist: {}\n",
                dest_dir.join("../basis").display()
            )],
            "non-vacuity: the stat really goes through the destination"
        );

        fs::create_dir(&dest_dir).expect("pre-flight mkdir");
        assert!(
            warnings(&dest_dir, "../basis", None).is_empty(),
            "after get_local_name() the sibling basis exists, as for upstream"
        );
    }

    /// upstream: main.c:970-973 - a basis that is still missing from inside
    /// the destination is reported with the destination-anchored path, as one
    /// `MSG_WARNING` frame carrying its newline (log.c:551-562).
    #[test]
    fn a_missing_basis_is_framed_as_a_warning() {
        let temp = test_support::create_tempdir();
        let dest_dir = temp.path().join("dst");
        fs::create_dir(&dest_dir).expect("dst");

        assert_eq!(
            warnings(&dest_dir, "../absent", None),
            vec![format!(
                "--link-dest arg does not exist: {}\n",
                dest_dir.join("../absent").display()
            )]
        );
    }

    /// A daemon module reported its sanitized basis args when it resolved
    /// them (main.c:955 skips the `curr_dir` join under `sanitize_paths`), so
    /// the receiver must not report them a second time.
    #[test]
    fn a_daemon_module_is_not_warned_twice() {
        let temp = test_support::create_tempdir();
        let dest_dir = temp.path().join("dst");
        fs::create_dir(&dest_dir).expect("dst");

        assert!(warnings(&dest_dir, "../absent", Some(temp.path().to_path_buf())).is_empty());
    }
}

/// A server-mode receiver forwarding a local `--files-from` list to the sender
/// must reproduce upstream's `start_filesfrom_forwarding` framing decision: the
/// names ride the socket un-multiplexed (raw) below protocol 31 and MSG_DATA
/// framed at protocol >= 31.
///
/// upstream: io.c:1499 `if (protocol_version < 31 && OUT_MULTIPLEXED)` switches
/// the output stream to `MPLX_TO_BUFFERED` for the forwarding window.
#[cfg(test)]
mod files_from_forwarding_framing_tests {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    use protocol::ProtocolVersion;

    use crate::config::ServerConfig;
    use crate::flags::ParsedServerFlags;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    /// `MSG_DATA` tag byte: `MPLEX_BASE (7) + MSG_DATA (0)` in the header's high
    /// byte. A framed payload of length `L` is `[L, L>>8, L>>16, 7] ++ payload`.
    const MSG_DATA_TAG: u8 = 7;

    /// A capturing `Write` sink shared with the caller so the test can inspect
    /// the exact wire bytes the multiplexed writer emitted.
    #[derive(Clone, Default)]
    struct SharedSink(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SharedSink {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    fn handshake(proto: u8) -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(proto).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// Builds a server-mode receiver whose local `--files-from` points at
    /// `path`, then forwards it through a freshly multiplexed [`ServerWriter`],
    /// returning the captured wire bytes.
    fn forward(proto: u8, path: &str) -> Vec<u8> {
        forward_with(proto, path, |_| {})
    }

    /// [`forward`] with `configure` applied to the receiver's config first.
    fn forward_with(proto: u8, path: &str, configure: impl FnOnce(&mut ServerConfig)) -> Vec<u8> {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(proto).unwrap(),
            flags: ParsedServerFlags::default(),
            ..Default::default()
        };
        // Server-side receiver with a real local files-from path (not "-").
        config.connection.client_mode = false;
        config.file_selection.files_from_path = Some(path.to_owned());
        configure(&mut config);

        let hs = handshake(proto);
        let ctx = ReceiverContext::new_for_test(&hs, config);

        let sink = SharedSink::default();
        // Upstream multiplexes the server-receiver's output for protocol >= 23
        // (start_server -> io_start_multiplex_out); reproduce that here.
        let mut writer = ServerWriter::new_plain(sink.clone())
            .activate_multiplex()
            .expect("activate multiplex");
        ctx.forward_files_from_to_sender(&mut writer)
            .expect("forward files-from");
        sink.bytes()
    }

    /// Writes a two-name newline-delimited files-from list and returns the raw
    /// payload the forwarder stages (what upstream would place on the wire).
    fn write_list(dir: &std::path::Path) -> (String, Vec<u8>) {
        let path = dir.join("list");
        std::fs::write(&path, b"alpha\nbeta\n").expect("write list");
        let mut expected = Vec::new();
        let file = std::fs::File::open(&path).expect("open list");
        protocol::forward_files_from(&mut io::BufReader::new(file), &mut expected, false, None)
            .expect("stage payload");
        (path.to_string_lossy().into_owned(), expected)
    }

    /// upstream: io.c:1610 - at protocol 29 (< 31) the forwarded names are sent
    /// raw, with no `MSG_DATA` framing, so a real upstream sender's `read_line`
    /// consumes the bytes verbatim.
    #[test]
    fn proto29_forwards_names_raw() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, expected) = write_list(dir.path());
        let bytes = forward(29, &path);
        assert_eq!(
            bytes, expected,
            "protocol 29 must forward files-from names un-multiplexed (raw)"
        );
    }

    /// upstream: io.c:1342 - at protocol 30 (< 31) the stream is still switched
    /// to buffered, so the names remain raw even though the server output is
    /// multiplexed.
    #[test]
    fn proto30_forwards_names_raw() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, expected) = write_list(dir.path());
        let bytes = forward(30, &path);
        assert_eq!(
            bytes, expected,
            "protocol 30 must forward files-from names un-multiplexed (raw)"
        );
    }

    /// upstream: io.c:1499 - at protocol 31+ the stream stays multiplexed, so
    /// the forwarded names are wrapped in a single `MSG_DATA` frame.
    #[test]
    fn proto31_forwards_names_framed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, expected) = write_list(dir.path());
        let bytes = forward(31, &path);

        assert_ne!(bytes, expected, "protocol 31 must MSG_DATA-frame the names");
        assert_eq!(
            bytes.len(),
            expected.len() + 4,
            "expected one MSG_DATA header (4 bytes) plus the payload"
        );
        let len = u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16);
        assert_eq!(len as usize, expected.len(), "framed length mismatch");
        assert_eq!(bytes[3], MSG_DATA_TAG, "high byte must be the MSG_DATA tag");
        assert_eq!(&bytes[4..], expected.as_slice(), "framed payload mismatch");
    }

    /// Forwards an ISO-8859-1 list naming `café` at protocol 29 (raw wire)
    /// from a receiver whose local charset is ISO-8859-1.
    #[cfg(feature = "iconv")]
    fn forward_latin1_list(protect_args: bool) -> Vec<u8> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("list");
        std::fs::write(&path, b"caf\xE9\n").expect("write list");
        forward_with(29, &path.to_string_lossy(), |config| {
            config.connection.iconv = Some(
                protocol::iconv::FilenameConverter::new("ISO-8859-1", "UTF-8").expect("converter"),
            );
            config.connection.protect_args = protect_args;
        })
    }

    /// upstream: compat.c:836-843 - without protect_args `filesfrom_convert`
    /// stays clear, so the names leave exactly as the list holds them.
    #[cfg(feature = "iconv")]
    #[test]
    fn forwards_names_unconverted_without_protect_args() {
        assert_eq!(forward_latin1_list(false), b"caf\xE9\0\0");
    }

    /// upstream: io.c:521 - under protect_args each name is converted with
    /// ic_send before it is forwarded.
    #[cfg(feature = "iconv")]
    #[test]
    fn forwards_names_converted_under_protect_args() {
        assert_eq!(forward_latin1_list(true), b"caf\xC3\xA9\0\0");
    }
}

/// Delta-transmission notice routing: upstream prints the line locally on a
/// client generator but frames it as `MSG_INFO` on a server generator, so the
/// far-end client both renders it and counts its bytes in `received`
/// (upstream: generator.c:3300-3304, log.c:626-642).
#[cfg(test)]
mod delta_transmission_notice_tests {
    use std::io;

    use logging::{DiagnosticEvent, VerbosityConfig, drain_events};
    use protocol::ProtocolVersion;

    use crate::config::ServerConfig;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::role::ServerRole;

    /// Captures `MSG_INFO` payloads so the tests can assert the framed bytes.
    #[derive(Default)]
    struct CaptureWriter {
        infos: Vec<String>,
    }

    impl crate::writer::MsgInfoSender for CaptureWriter {
        fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
            self.infos.push(String::from_utf8_lossy(data).into_owned());
            Ok(())
        }
    }

    fn handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    fn context(client_mode: bool, whole_file: bool) -> ReceiverContext {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            ..Default::default()
        };
        config.connection.client_mode = client_mode;
        config.flags.whole_file = whole_file;
        ReceiverContext::new_for_test(&handshake(), config)
    }

    fn init_verbosity(flist_level: u8) {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.flist = flist_level;
        logging::init(cfg);
        let _ = drain_events();
    }

    /// A server generator at `DEBUG_GTE(FLIST, 1)` must put the notice on the
    /// wire: the far-end client renders it AND counts its frame in `received`
    /// (the -vv byte-accounting parity this fix restores).
    #[test]
    fn server_mode_frames_notice_as_msg_info() {
        init_verbosity(1);
        let mut writer = CaptureWriter::default();
        context(false, false).emit_delta_transmission_notice(&mut writer);
        assert_eq!(
            writer.infos,
            vec!["delta-transmission enabled\n".to_owned()]
        );

        let mut writer = CaptureWriter::default();
        context(false, true).emit_delta_transmission_notice(&mut writer);
        assert_eq!(
            writer.infos,
            vec!["delta-transmission disabled for local transfer or --whole-file\n".to_owned()]
        );
    }

    /// Below the gate (default verbosity) nothing crosses the wire - the
    /// notice must not inflate quiet transfers.
    #[test]
    fn server_mode_is_silent_below_flist_gate() {
        init_verbosity(0);
        let mut writer = CaptureWriter::default();
        context(false, false).emit_delta_transmission_notice(&mut writer);
        assert!(
            writer.infos.is_empty(),
            "gated notice leaked: {:?}",
            writer.infos
        );
    }

    /// A client generator (pull) owns its stdout: the notice stays a local
    /// debug emission and never becomes a frame, since framing it would send
    /// generator chatter TO the server.
    #[test]
    fn client_mode_emits_locally_not_framed() {
        init_verbosity(1);
        let mut writer = CaptureWriter::default();
        context(true, false).emit_delta_transmission_notice(&mut writer);
        assert!(
            writer.infos.is_empty(),
            "client mode must not frame: {:?}",
            writer.infos
        );
        let local: Vec<String> = drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert!(
            local.iter().any(|m| m == "delta-transmission enabled"),
            "client-side local emission missing: {local:?}"
        );
    }
}
