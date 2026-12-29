//! Server configuration construction for SSH pull (receiver) and push
//! (generator) roles.
//!
//! Translates a [`ClientConfig`] into a [`ServerConfig`], propagating
//! long-form-only flags absent from the compact letter string and wiring
//! `--files-from` for the local sender.

use std::ffi::OsString;

use super::super::super::config::ClientConfig;
use super::super::super::error::{ClientError, invalid_argument_error};
use super::super::flags;
use crate::server::{ServerConfig, ServerRole};

/// Builds server configuration for receiver role (pull transfer).
pub(in crate::client::remote) fn build_server_config_for_receiver(
    config: &ClientConfig,
    local_paths: &[OsString],
) -> Result<ServerConfig, ClientError> {
    let flag_string = flags::build_server_flag_string(config);
    let args: Vec<OsString> = local_paths.to_vec();

    let mut server_config =
        ServerConfig::from_flag_string_and_args(ServerRole::Receiver, flag_string, args)
            .map_err(|e| invalid_argument_error(&format!("invalid server config: {e}"), 1))?;

    // Propagate long-form-only flags that aren't part of the compact flag string.
    // upstream: numeric_ids and delete are --numeric-ids / --delete-* long-form args only.
    server_config.flags.numeric_ids = crate::server::NumericIds::from_client(config.numeric_ids());
    server_config.flags.delete = config.delete_mode().is_enabled() || config.delete_excluded();
    server_config.file_selection.size_only = config.size_only();
    // upstream: options.c:3654-3692 - the alt-dest args (--compare-dest,
    // --copy-dest, --link-dest) live inside the `if (am_sender)` server_options
    // block, so on a pull they are never sent over the wire to the remote
    // sender; the local client IS the receiver and applies them itself in
    // try_dests_reg() (generator.c:1388). Carry them onto the local receiver
    // config here so the receiver hard-links / copies / skips unchanged files
    // against the reference dirs. Without this the ssh pull transferred every
    // file whole, while the daemon pull (server_config.rs:30) hard-linked.
    server_config.reference_directories = config.reference_directories().to_vec();
    // upstream: backup.c:make_backup() runs on the receiver, invoked from
    // generator.c/receiver.c. `make_backups` rides in the compact flag string as
    // 'b' (options.c:3360-3361), so flags.backup is already set here; but
    // --backup-dir / --suffix are long-form values finalized in the local popt
    // parse (options.c:2918-2960) and never delivered onto the receiver config.
    // On a pull the local client IS the receiver, so carry backup_dir/backup_suffix
    // here - otherwise effective_backup_suffix() falls back to "~" and the backup
    // lands beside the file instead of in --backup-dir (local/daemon pulls kept
    // them and behaved correctly).
    server_config.backup_dir = config.backup_directory().map(std::path::Path::to_path_buf);
    server_config.backup_suffix = config
        .backup_suffix()
        .map(|s| s.to_string_lossy().into_owned());
    // upstream: --chmod is parsed into `chmod_modes` (options.c:2185) and is
    // never placed in server_options, so it is never forwarded to the remote
    // sender. On a pull the local client IS the receiver and applies the
    // modifiers itself as it reads each incoming flist entry (flist.c:1244-1245
    // recv_file_entry() -> tweak_mode()). Carry them onto the local receiver
    // config here; without this the ssh pull left every regular file at its
    // source mode while local copies applied --chmod correctly.
    server_config.chmod = config.chmod().cloned();
    // upstream: options.c:3745-3746 - `--mkpath` is forwarded to the remote only
    // inside the `if (am_sender)` server_options block, so on a pull it never
    // rides the wire; the local client IS the receiver and creates the dest-arg
    // path chain itself in get_local_name() (main.c:791 make_path under mkpath).
    // Carry it onto the local receiver config here. Without this the ssh pull to
    // a missing deep destination failed with "failed to create destination root
    // ... No such file or directory" while local copies honored --mkpath.
    server_config.flags.mkpath = config.mkpath();
    // upstream: build_server_flag_string no longer packs the compact 'P' letter,
    // and 'D' now tracks devices only, so carry keep_partial and specials onto
    // the local half here (mirrors --partial / --specials|--no-specials which the
    // wire generator emits long-form).
    server_config.flags.partial = config.partial();
    server_config.flags.devices = config.preserve_devices();
    server_config.flags.specials = config.preserve_specials();
    server_config.flags.drop_devices = config.drop_devices();
    // upstream flist.c:flist_sort_and_clean prunes empty dirs on the receiver
    // (prune_empty_dirs && !am_sender); on a pull the local client IS the receiver,
    // and -m is never sent over the wire (options.c gates it on am_sender), so the
    // flag must be carried onto the local receiver config here.
    server_config.flags.prune_empty_dirs = config.prune_empty_dirs();
    // upstream generator.c:2165 never creates a directory absent at the
    // destination under --existing (ignore_non_existing); on a pull the local
    // client IS the receiver and --existing is a long-form-only flag absent from
    // the compact letter string, so carry it onto the local receiver config here.
    server_config.file_selection.existing_only = config.existing_only();
    // upstream generator.c:2198 skips any file already present at the destination
    // under --ignore-existing (`if (ignore_existing > 0 && statret == 0)` early
    // goto cleanup). options.c:3662-3663 forwards --ignore-existing to the remote
    // only inside the `if (am_sender)` server_options block, so on a pull it is
    // never sent over the wire; the local client IS the receiver and applies it
    // itself. Carry it onto the local receiver config here, mirroring
    // existing_only above. Without this the ssh pull re-transferred and
    // overwrote existing destination files instead of skipping them.
    server_config.file_selection.ignore_existing = config.ignore_existing();
    // upstream: options.c:3674-3677 forwards --temp-dir to the remote only inside
    // the `if (am_sender)` server_options block, so on a pull it is never sent
    // over the wire; the local client IS the receiver and stages the temp file
    // itself (receiver.c:434 open_tmpfile() honours tmpdir). Carry it onto the
    // local receiver config here - without this the ssh pull staged the temp file
    // in the destination directory, ignoring --temp-dir (local copies honoured it).
    server_config.temp_dir = config.temp_directory().map(std::path::Path::to_path_buf);
    // upstream rsync.c:745 adds ATTRS_SKIP_MTIME for `omit_dir_times && S_ISDIR`,
    // and generator.c:3279 gates need_retouch_dir_times on !omit_dir_times.
    // options.c:3376-3377 packs the compact 'O' into server_options only when
    // am_sender, so on a pull -O never rides the wire; the local client IS the
    // receiver and must apply it itself. Carry it onto the local receiver config
    // here - without this the ssh pull set directory mtimes from the source while
    // local copies left them at the current time.
    server_config.flags.omit_dir_times = config.omit_dir_times();
    // upstream: options.c:2771-2772 / generator.c:2020 - a single source operand with
    // no destination implies list-only. On a pull the local client IS the
    // receiver and `list_only` is a long-form-only concern absent from the
    // compact letter string, so carry it onto the local receiver config here.
    // Without this the receiver renders the flist AND writes files (the compact
    // 'n' is no longer packed for list-only after decoupling it from dry_run).
    server_config.flags.list_only = config.list_only();
    // upstream: options.c:839 / receiver.c:887,1462-1495 - --delay-updates is a
    // plain receiver-side option (no am_sender gate) that stages updates into
    // the partial dir and renames them in the phase-2 sweep. options.c:3622-3628
    // forwards --delay-updates to the remote only on a push (partial_dir &&
    // am_sender); on a pull the local client IS the receiver and the flag is
    // never sent over the wire, so carry it onto the local receiver config here.
    // Without this the receiver updates files in place, defeating --delay-updates.
    server_config.write.delay_updates = config.delay_updates();
    server_config.write.delay_symlinks = config.delay_symlinks();
    // upstream: options.c:3656-3657 - `if (am_sender) { if (usermap) ... }`
    // forwards --usermap to the remote only on a push. On a pull the local
    // client IS the receiver and applies the uid name-map itself as it reads
    // the incoming id list (receiver/file_list/id_lists.rs). Carry it onto the
    // local receiver config here; without this the ssh pull silently ignored
    // --usermap while local and daemon pulls remapped ownership.
    server_config.user_mapping = config.user_mapping().cloned();
    // upstream: options.c:3659-3660 - `if (am_sender) { if (groupmap) ... }`
    // is the gid counterpart of --usermap above; same pull rationale.
    server_config.group_mapping = config.group_mapping().cloned();
    // upstream: options.c:3679-3680 - `if (am_sender && do_fsync) --fsync`.
    // --fsync is applied by the receiver, which fsync()s each committed file
    // (syscall.c do_fsync), so on a pull the local client IS the receiver and
    // must carry the flag; it rides the wire only on a push. The daemon pull
    // already sets this in apply_common_daemon_config; both ssh builders dropped
    // it, so the ssh pull never fsync'd its writes.
    server_config.write.fsync = config.fsync();
    // upstream: options.c:3728-3729 - `if (write_devices && am_sender)
    // --write-devices`. --write-devices makes the receiver write file content
    // in-place into an existing device node (receiver.c: write_devices &&
    // IS_DEVICE), so on a pull the local client IS the receiver and must carry
    // it; it rides the wire only on a push.
    server_config.write.write_devices = config.write_devices();
    // upstream: options.c:3371-3373 - `if (am_sender) { if (keep_dirlinks)
    // argstr[x++] = 'K'; }`. -K makes the receiver follow a symlink-to-dir at
    // the destination instead of clobbering it (receiver/directory/creation.rs),
    // so on a pull the local client IS the receiver and must carry the flag; the
    // compact 'K' letter is emitted only when the local side is the sender.
    server_config.flags.keep_dirlinks = config.keep_dirlinks();
    // upstream: options.c:3380-3384 - `if (am_sender) { if (fuzzy_basis) {
    // argstr[x++] = 'y'; ... } }`. -y/--fuzzy lets the receiver pick a similar
    // basis file for the delta, so on a pull the local client IS the receiver
    // and must carry the fuzzy level; the compact 'y' letter is emitted only
    // when the local side is the sender.
    server_config.flags.fuzzy_level = config.fuzzy_level();
    // upstream: options.c:3378-3379 - `if (am_sender) { ... if (omit_link_times)
    // argstr[x++] = 'J'; }`. -J/--omit-link-times skips a received symlink's
    // mtime (rsync.c:746 adds ATTRS_SKIP_MTIME for `omit_link_times &&
    // S_ISLNK`), so on a pull the local client IS the receiver and must carry
    // the flag; the compact 'J' letter is emitted only when the local side is
    // the sender. Without this the ssh pull set symlink mtimes from the source
    // while the local copy executor honoured -J.
    server_config.flags.omit_link_times = config.omit_link_times();
    // upstream: options.c:3422-3423 - `else if (preserve_executability &&
    // am_sender) argstr[x++] = 'E';`. -E/--executability copies the source
    // executability bits when perms are not otherwise preserved
    // (rsync.c:477), so on a pull the local client IS the receiver and must
    // carry the flag; the compact 'E' letter is emitted only when the local
    // side is the sender. Without this the ssh pull left files at their existing
    // mode while the local copy executor honoured -E.
    server_config.flags.preserve_executability = config.preserve_executability();

    // A custom `--out-format` makes the local receiver buffer a metadata event
    // per logged entry (instead of writing its own itemize string) so the client
    // can render the template - the pull counterpart of the sender-side flag set
    // for a push (see InfoFlags::out_format_active). The SSH pull driver drains
    // and renders these; a path that sets this without draining would suppress
    // the receiver's default output, so keep the two wired together.
    server_config.flags.info_flags.out_format_active = config.render_out_format_locally();
    // upstream stdout_format_has_i - gates the receiver's `created directory`
    // notice on a dest-creating pull (main.c:882-883). True under `-i` or a
    // custom `--out-format` carrying `%i`; false for a `%i`-less template.
    server_config.flags.info_flags.out_format_forwards_i = config.out_format_forwards_i();

    flags::apply_only_write_batch_for_receiver(config, &mut server_config);
    flags::apply_common_server_flags(config, &mut server_config);
    Ok(server_config)
}

/// Builds server configuration for generator role (push transfer).
///
/// Propagates `--files-from` plumbing for the local sender (generator) so the
/// file list is built from the requested entry list rather than the source
/// directory's full tree walk.
///
/// # Upstream Reference
///
/// - `options.c:3140-3185` - the sender opens a local files-from file (or
///   sets up filesfrom_fd for remote/stdin sources).
/// - `flist.c:2875-2897` - `send_file_list()` chdirs to `argv[0]` then reads
///   filenames from `filesfrom_fd` to emit the file list.
/// - `main.c:1505-1506` - when `filesfrom_host` is non-NULL, the sender
///   wires `filesfrom_fd = f_in` so the remote forwards bytes via the wire.
pub(in crate::client::remote) fn build_server_config_for_generator(
    config: &ClientConfig,
    local_paths: &[OsString],
) -> Result<ServerConfig, ClientError> {
    let flag_string = flags::build_server_flag_string(config);
    let args: Vec<OsString> = local_paths.to_vec();

    let mut server_config =
        ServerConfig::from_flag_string_and_args(ServerRole::Generator, flag_string, args)
            .map_err(|e| invalid_argument_error(&format!("invalid server config: {e}"), 1))?;

    // upstream: io.c:1022-1050 / main.c:1176 - on a push the local client IS the
    // sender and paces its own outbound socket writes. Carry the parsed
    // `--bwlimit` rate onto the in-process generator config; the remote
    // receiver ignores its forwarded copy (main.c:1176).
    server_config.connection.bwlimit = config
        .bandwidth_limit()
        .map(crate::client::config::BandwidthLimit::into_components);

    // Propagate long-form-only flags that aren't part of the compact flag string.
    // upstream: numeric_ids and delete are --numeric-ids / --delete-* long-form args only.
    server_config.flags.numeric_ids = crate::server::NumericIds::from_client(config.numeric_ids());
    server_config.flags.delete = config.delete_mode().is_enabled() || config.delete_excluded();
    server_config.file_selection.size_only = config.size_only();
    // upstream: build_server_flag_string no longer packs the compact 'P' letter,
    // and 'D' now tracks devices only, so carry keep_partial and specials onto
    // the local half here (mirrors --partial / --specials|--no-specials which the
    // wire generator emits long-form).
    server_config.flags.partial = config.partial();
    server_config.flags.devices = config.preserve_devices();
    server_config.flags.specials = config.preserve_specials();
    server_config.flags.drop_devices = config.drop_devices();
    // upstream: --chmod is parsed into `chmod_modes` (options.c:2185) and is
    // never placed in server_options, so it is never forwarded to the remote
    // receiver. On a push the local client IS the sender and applies the
    // modifiers itself as it builds each outgoing flist entry (flist.c:2039-2040
    // send_file_name() -> tweak_mode()). Carry them onto the local generator
    // config here; without this the ssh push left every file at its source mode
    // while local copies and pulls applied --chmod correctly.
    server_config.chmod = config.chmod().cloned();

    // A custom `--out-format` makes the sender emit an itemize row per logged
    // entry so the client can render the template (see InfoFlags::out_format_active).
    server_config.flags.info_flags.out_format_active = config.render_out_format_locally();

    apply_files_from_for_sender(config, &mut server_config);
    flags::apply_only_write_batch_for_sender(config, &mut server_config);

    flags::apply_common_server_flags(config, &mut server_config);
    Ok(server_config)
}

/// Wires `--files-from` into a sender (`Generator`) server configuration.
///
/// The local sender resolves entries relative to `argv[0]` (the first transfer
/// operand) and emits a file list constrained to those entries instead of
/// walking the entire source tree. Without this wiring the generator would
/// recurse the absolute source directory and (under `--relative`, implied by
/// `--files-from`) mirror its absolute path on the destination - the exact
/// failure mode that surfaces in the upstream `files-from.test` SSH-push
/// invocation.
///
/// # Upstream Reference
///
/// - `options.c:3142-3143` - `filesfrom_fd = 0` for `--files-from=-` (stdin).
/// - `options.c:3184` - `filesfrom_fd = open_no_attacker_symlinks(files_from, ...)`
///   for local files.
/// - `main.c:1505-1506` - remote files-from wires `filesfrom_fd = f_in` after
///   `setup_protocol()`; the remote receiver forwards the list bytes over the
///   wire via `start_filesfrom_forwarding`.
fn apply_files_from_for_sender(config: &ClientConfig, server_config: &mut ServerConfig) {
    // upstream: options.c:3140-3185 / main.c:1505-1506 - the local sender
    // resolves a single files-from fd. A localhost:path hostspec is opened
    // locally here (never staged + wire-forwarded), matching a plain local
    // file; a remote-hosted list is read from the wire as `--files-from=-`.
    let plan = config.files_from().resolve_for(true, config.from0());
    if let Some(path) = plan.sender_files_from_path {
        server_config.file_selection.files_from_path = Some(path);
        server_config.file_selection.files_from_stdin = plan.sender_reads_stdin;
        server_config.file_selection.from0 = plan.sender_from0;
    }
    server_config.file_selection.files_from_names = config.listed_names().map(|listed| {
        let names = listed.names.iter();
        names.map(|name| name.as_encoded_bytes().to_vec()).collect()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::config::ReferenceDirectoryKind;

    /// Builds a `ClientConfig` carrying the requested batch mode.
    fn config_with_batch_mode(mode: engine::batch::BatchMode) -> ClientConfig {
        ClientConfig::builder()
            .batch_config(Some(engine::batch::BatchConfig::new(
                mode,
                "/tmp/batch".to_owned(),
                32,
            )))
            .build()
    }

    /// upstream `sender.c:557` binds `f_xfer` from the global `write_batch`
    /// before the send loop starts. oc's sender reads that decision off its
    /// in-process `ServerConfig`, which is parsed from the compact flag string
    /// and never sees this long-form-only option, so the push builder has to
    /// carry it explicitly. Without the flag the sender keeps streaming tokens
    /// at a remote receiver that `--only-write-batch=X` just put into dry-run
    /// and which reads none of them - the transfer stalls out at exit 12.
    #[test]
    fn generator_config_carries_only_write_batch() {
        let config = config_with_batch_mode(engine::batch::BatchMode::OnlyWrite);
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("src")]).unwrap();
        assert!(server_config.flags.only_write_batch);
    }

    /// `--write-batch` (upstream `write_batch > 0`) performs a real transfer AND
    /// records it, so the token stream must keep its wire route and only be teed
    /// (`io.c:2640`). Diverting here would starve the live remote receiver.
    #[test]
    fn generator_config_leaves_plain_write_batch_on_the_wire() {
        let config = config_with_batch_mode(engine::batch::BatchMode::Write);
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("src")]).unwrap();
        assert!(!server_config.flags.only_write_batch);
    }

    /// On an ssh pull the local client IS the receiver, and the alt-dest args
    /// (--compare-dest / --copy-dest / --link-dest) are never sent over the wire
    /// to the remote sender (upstream options.c:3654-3692 gates them on
    /// am_sender). The receiver applies them itself in try_dests_reg()
    /// (generator.c:1388), so the ssh receiver config must carry them locally -
    /// exactly as the daemon receiver builder does. Regression guard for the ssh
    /// pull that hard-linked nothing because reference_directories was empty
    /// while local and daemon pulls hard-linked correctly.
    #[test]
    fn receiver_config_propagates_reference_directories() {
        let config = ClientConfig::builder()
            .compare_destination("/tmp/compare")
            .link_destination("/prev")
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.reference_directories.len(), 2);
        assert_eq!(
            server_config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Compare
        );
        assert_eq!(
            server_config.reference_directories[0]
                .path()
                .to_str()
                .unwrap(),
            "/tmp/compare"
        );
        assert_eq!(
            server_config.reference_directories[1].kind(),
            ReferenceDirectoryKind::Link
        );
        assert_eq!(
            server_config.reference_directories[1]
                .path()
                .to_str()
                .unwrap(),
            "/prev"
        );
    }

    /// Without any alt-dest option the receiver config carries no reference
    /// directories, so the hard-link/copy/skip path stays disabled and every
    /// file transfers as before.
    #[test]
    fn receiver_config_without_alt_dest_has_no_reference_directories() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();
        assert!(server_config.reference_directories.is_empty());
    }

    /// On an ssh pull the local client IS the receiver and runs
    /// backup.c:make_backup() itself. `make_backups` rides in the compact 'b'
    /// letter, but --backup-dir / --suffix are long-form values finalized in the
    /// local popt parse (upstream options.c:2918-2960) and must be carried onto
    /// the receiver config. Regression guard for the ssh pull that wrote a "~"
    /// backup beside the file because backup_dir/backup_suffix were empty while
    /// local and daemon pulls placed the backup in --backup-dir.
    #[test]
    fn receiver_config_propagates_backup_dir_and_suffix() {
        let config = ClientConfig::builder()
            .backup(true)
            .backup_directory(Some("/bak"))
            .backup_suffix(Some(".old"))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.backup);
        assert_eq!(
            server_config.backup_dir.as_deref(),
            Some(std::path::Path::new("/bak"))
        );
        assert_eq!(server_config.backup_suffix.as_deref(), Some(".old"));
    }

    /// Without --backup the receiver config carries no backup directory or
    /// suffix, so the backup path stays disabled.
    #[test]
    fn receiver_config_without_backup_has_no_backup_dir() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.backup);
        assert!(server_config.backup_dir.is_none());
        assert!(server_config.backup_suffix.is_none());
    }

    /// On an ssh pull the local client IS the receiver and applies
    /// --ignore-existing itself (upstream generator.c:2198 skips existing dest
    /// files). options.c:3662-3663 forwards the flag to the remote only when
    /// am_sender, so on a pull it never rides the wire and must be carried onto
    /// the receiver config. Regression guard for the ssh pull that overwrote an
    /// existing destination file instead of skipping it.
    #[test]
    fn receiver_config_propagates_ignore_existing() {
        let config = ClientConfig::builder().ignore_existing(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.file_selection.ignore_existing);
    }

    /// Without --ignore-existing the receiver config leaves the flag clear, so
    /// normal transfers still update existing destination files.
    #[test]
    fn receiver_config_without_ignore_existing_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.file_selection.ignore_existing);
    }

    /// On an ssh pull the local client IS the receiver and applies `--chmod`
    /// itself. `--chmod` is never forwarded to the remote sender (upstream
    /// options.c:2185 parses it into `chmod_modes`, absent from server_options),
    /// so the receiver applies it as it reads each flist entry
    /// (flist.c:1244-1245). The receiver config must carry the parsed modifiers.
    /// Regression guard for the ssh pull that left files at their source mode
    /// while local copies applied `--chmod`.
    #[test]
    fn receiver_config_propagates_chmod() {
        let modifiers = ::metadata::ChmodModifiers::parse("D2755,F640").expect("parse chmod spec");
        let config = ClientConfig::builder()
            .chmod(Some(modifiers.clone()))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.chmod.as_ref(), Some(&modifiers));
    }

    /// Without `--chmod` the receiver config carries no chmod modifiers, so the
    /// destination mode is preserved exactly as sent.
    #[test]
    fn receiver_config_without_chmod_has_none() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.chmod.is_none());
    }

    /// On an ssh pull the local client IS the receiver and applies --usermap
    /// itself as it reads the incoming id list (receiver/file_list/id_lists.rs).
    /// Upstream options.c:3656-3657 forwards --usermap to the remote only when
    /// am_sender, so on a pull it never rides the wire and must be carried onto
    /// the receiver config. Regression guard for the ssh pull that ignored
    /// --usermap while the daemon pull remapped ownership.
    #[cfg(unix)]
    #[test]
    fn receiver_config_propagates_usermap() {
        let mapping = ::metadata::UserMapping::parse("*:5678").expect("parse usermap");
        let config = ClientConfig::builder()
            .user_mapping(Some(mapping.clone()))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.user_mapping.as_ref(), Some(&mapping));
    }

    /// The gid counterpart of --usermap (upstream options.c:3659-3660).
    #[cfg(unix)]
    #[test]
    fn receiver_config_propagates_groupmap() {
        let mapping = ::metadata::GroupMapping::parse("*:1234").expect("parse groupmap");
        let config = ClientConfig::builder()
            .group_mapping(Some(mapping.clone()))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.group_mapping.as_ref(), Some(&mapping));
    }

    /// Without --usermap/--groupmap the receiver config carries no id maps.
    #[test]
    fn receiver_config_without_id_maps_has_none() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.user_mapping.is_none());
        assert!(server_config.group_mapping.is_none());
    }

    /// On an ssh pull the local client IS the receiver and fsync()s each
    /// committed file under --fsync. Upstream options.c:3679-3680 forwards
    /// --fsync to the remote only when am_sender, so on a pull it must be carried
    /// onto the receiver config. Regression guard for the ssh pull that never
    /// fsync'd its writes while the daemon pull did.
    #[test]
    fn receiver_config_propagates_fsync() {
        let config = ClientConfig::builder().fsync(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.write.fsync);
    }

    /// On an ssh pull the local client IS the receiver and writes file content
    /// in-place into an existing device node under --write-devices. Upstream
    /// options.c:3728-3729 forwards it to the remote only when am_sender.
    #[test]
    fn receiver_config_propagates_write_devices() {
        let config = ClientConfig::builder().write_devices(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.write.write_devices);
    }

    /// upstream stdout_format_has_i gates the receiver's `created directory`
    /// notice on a dest-creating pull. A custom `--out-format` carrying `%i`
    /// sets it; the flag must reach the receiver's InfoFlags so the notice
    /// fires without the `-i` flag (previously it was tied to `info_flags.itemize`).
    #[test]
    fn receiver_config_propagates_out_format_forwards_i() {
        let with_i = ClientConfig::builder().out_format_forwards_i(true).build();
        let sc = build_server_config_for_receiver(&with_i, &[OsString::from("dest")]).unwrap();
        assert!(sc.flags.info_flags.out_format_forwards_i);

        let without = ClientConfig::builder().out_format_forwards_i(false).build();
        let sc = build_server_config_for_receiver(&without, &[OsString::from("dest")]).unwrap();
        assert!(!sc.flags.info_flags.out_format_forwards_i);
    }

    /// On an ssh pull the local client IS the receiver and follows a
    /// symlink-to-dir at the destination under -K. Upstream options.c:3371-3373
    /// packs the compact 'K' only when am_sender.
    #[test]
    fn receiver_config_propagates_keep_dirlinks() {
        let config = ClientConfig::builder().keep_dirlinks(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.keep_dirlinks);
    }

    /// On an ssh pull the local client IS the receiver and picks a fuzzy basis
    /// under -y/--fuzzy. Upstream options.c:3380-3384 packs the compact 'y' only
    /// when am_sender.
    #[test]
    fn receiver_config_propagates_fuzzy_level() {
        let config = ClientConfig::builder().fuzzy_level(2).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.flags.fuzzy_level, 2);
    }

    /// On an ssh pull the local client IS the receiver and stages updates into
    /// the partial dir then renames them in the phase-2 sweep under
    /// --delay-updates (upstream receiver.c:887,1462-1495). options.c:3622-3628
    /// forwards it to the remote only on a push (partial_dir && am_sender), so on
    /// a pull it never rides the wire and must be carried onto the receiver
    /// config. Regression guard for the ssh pull that updated files in place.
    #[test]
    fn receiver_config_propagates_delay_updates() {
        let config = ClientConfig::builder().delay_updates(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.write.delay_updates);
    }

    /// On an ssh pull a single source operand with no destination implies
    /// list-only (upstream options.c:2771-2772 / generator.c:2020). `list_only` is a
    /// long-form-only concern absent from the compact letter string and must be
    /// carried onto the receiver config. Regression guard for the ssh pull that
    /// rendered the flist AND wrote files.
    #[test]
    fn receiver_config_propagates_list_only() {
        let config = ClientConfig::builder().list_only(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.list_only);
    }

    /// Without --fsync/-K/-y/--write-devices/--delay-updates/--list-only the
    /// receiver config leaves those flags clear, so a normal ssh pull is
    /// unaffected.
    #[test]
    fn receiver_config_without_receiver_only_flags_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.write.fsync);
        assert!(!server_config.write.write_devices);
        assert!(!server_config.flags.keep_dirlinks);
        assert_eq!(server_config.flags.fuzzy_level, 0);
        assert!(!server_config.write.delay_updates);
        assert!(!server_config.flags.list_only);
    }

    /// On an ssh pull the local client IS the receiver and stages the temp file
    /// itself (upstream receiver.c:434 open_tmpfile() honours tmpdir).
    /// options.c:3674-3677 forwards --temp-dir to the remote only when am_sender,
    /// so on a pull it never rides the wire and must be carried onto the receiver
    /// config. Regression guard for the ssh pull that staged temps in the
    /// destination directory instead of --temp-dir.
    #[test]
    fn receiver_config_propagates_temp_dir() {
        let config = ClientConfig::builder()
            .temp_directory(Some("/var/tmp/rsync"))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(
            server_config.temp_dir.as_deref(),
            Some(std::path::Path::new("/var/tmp/rsync"))
        );
    }

    /// Without --temp-dir the receiver config leaves temp_dir unset, so temps
    /// stage alongside the destination exactly as before.
    #[test]
    fn receiver_config_without_temp_dir_stays_none() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.temp_dir.is_none());
    }

    /// On an ssh pull the local client IS the receiver and applies
    /// --omit-dir-times itself (upstream rsync.c:745 skips a directory's mtime,
    /// generator.c:3279 gates the retouch pass). options.c:3376-3377 packs the
    /// compact 'O' only when am_sender, so on a pull it never rides the wire and
    /// must be carried onto the receiver config. Regression guard for the ssh
    /// pull that set directory mtimes from the source.
    #[test]
    fn receiver_config_propagates_omit_dir_times() {
        let config = ClientConfig::builder().omit_dir_times(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.omit_dir_times);
    }

    /// Without --omit-dir-times the receiver config leaves the flag clear, so
    /// directory mtimes are preserved as before.
    #[test]
    fn receiver_config_without_omit_dir_times_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.omit_dir_times);
    }

    /// On an ssh pull the local client IS the receiver and applies
    /// --omit-link-times itself (upstream rsync.c:746 adds ATTRS_SKIP_MTIME for
    /// a symlink). options.c:3378-3379 packs the compact 'J' only when
    /// am_sender, so on a pull it never rides the wire and must be carried onto
    /// the receiver config. Regression guard for the ssh pull that set symlink
    /// mtimes from the source while the local copy executor honoured -J.
    #[test]
    fn receiver_config_propagates_omit_link_times() {
        let config = ClientConfig::builder().omit_link_times(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.omit_link_times);
    }

    /// Without --omit-link-times the receiver config leaves the flag clear, so
    /// symlink mtimes are preserved as before.
    #[test]
    fn receiver_config_without_omit_link_times_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.omit_link_times);
    }

    /// On an ssh pull the local client IS the receiver and applies -E itself
    /// (upstream rsync.c:477 layers the source executability bits on the
    /// destination mode). options.c:3422-3423 packs the compact 'E' only when
    /// am_sender, so on a pull it never rides the wire and must be carried onto
    /// the receiver config. Regression guard for the ssh pull that left files at
    /// their existing mode while the local copy executor honoured -E.
    #[test]
    fn receiver_config_propagates_preserve_executability() {
        let config = ClientConfig::builder().executability(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.preserve_executability);
    }

    /// Without -E the receiver config leaves the flag clear.
    #[test]
    fn receiver_config_without_preserve_executability_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.preserve_executability);
    }

    /// On an ssh pull the local client IS the receiver and creates the dest-arg
    /// path chain itself. `--mkpath` is forwarded to the remote only when
    /// am_sender (upstream options.c:3745-3746), so on a pull it never rides the
    /// wire and must be carried onto the receiver config. Regression guard for
    /// the ssh pull that failed with "failed to create destination root ... No
    /// such file or directory" against a missing deep destination while local
    /// copies honored --mkpath.
    #[test]
    fn receiver_config_propagates_mkpath() {
        let config = ClientConfig::builder().mkpath(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.mkpath);
    }

    /// Without `--mkpath` the receiver config leaves the flag clear, so a missing
    /// destination parent stays a fatal error, matching upstream main.c:871-876.
    #[test]
    fn receiver_config_without_mkpath_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.mkpath);
    }

    /// On an ssh pull the local client IS the receiver, so `--fake-super`
    /// (upstream rsync.1: "only affects the side where the option is used")
    /// applies directly without riding the wire. Regression guard: the receiver
    /// config previously never carried this flag, so an ssh pull never stashed
    /// `user.rsync.%stat` even though the local-copy path did.
    #[test]
    fn receiver_config_propagates_fake_super() {
        let config = ClientConfig::builder().fake_super(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.fake_super);
    }

    /// Without `--fake-super` the receiver config leaves the flag clear.
    #[test]
    fn receiver_config_without_fake_super_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.fake_super);
    }

    /// On an ssh push the local client IS the sender and applies `--chmod`
    /// itself as it builds each outgoing flist entry (upstream flist.c:2039-2040
    /// send_file_name() -> tweak_mode()). `--chmod` is never forwarded to the
    /// remote receiver, so the generator config must carry the parsed modifiers.
    /// Regression guard for the ssh push that left files at their source mode
    /// while local copies and pulls applied `--chmod`.
    #[test]
    fn generator_config_propagates_chmod() {
        let modifiers = ::metadata::ChmodModifiers::parse("D2755,F640").expect("parse chmod spec");
        let config = ClientConfig::builder()
            .chmod(Some(modifiers.clone()))
            .build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("/tmp/source")]).unwrap();

        assert_eq!(server_config.chmod.as_ref(), Some(&modifiers));
    }

    /// Without `--chmod` the generator config carries no chmod modifiers, so the
    /// source mode travels unchanged.
    #[test]
    fn generator_config_without_chmod_has_none() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("/tmp/source")]).unwrap();

        assert!(server_config.chmod.is_none());
    }

    /// On an ssh push the local client IS the sender, so `--fake-super`
    /// (upstream rsync.1: "only affects the side where the option is used")
    /// applies directly: the generator reads back a source's `user.rsync.%stat`
    /// override instead of the raw inode (transfer/generator/file_list/entry/
    /// create.rs `fake_super_override`). Regression guard: the generator config
    /// previously never carried this flag.
    #[test]
    fn generator_config_propagates_fake_super() {
        let config = ClientConfig::builder().fake_super(true).build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("/tmp/source")]).unwrap();

        assert!(server_config.fake_super);
    }

    /// Without `--fake-super` the generator config leaves the flag clear.
    #[test]
    fn generator_config_without_fake_super_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("/tmp/source")]).unwrap();

        assert!(!server_config.fake_super);
    }
}
