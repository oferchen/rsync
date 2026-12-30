// Parsing of the long-form options upstream `server_options()` sends after the
// compact flag string, plus detection of client-only batch flags that must
// never reach the daemon.
/// Applies long-form arguments from the client to the server configuration.
///
/// Upstream rsync's `server_options()` (options.c:3321-3768) sends many options
/// as long-form arguments that are not encoded in the compact flag string.
/// The daemon must parse these to correctly configure the transfer.
///
/// Returns `Some(rejection)` when an argument must abort the session rather
/// than be applied. The caller surfaces that as an `@ERROR` and exits instead
/// of letting the argument drive a silent connection close mid file-list
/// framing, or - worse for a bad value - be silently ignored. See
/// [`ClientArgRejection`] for the two upstream rules involved.
///
/// # Upstream Reference
///
/// - `options.c:2379-2382` - unknown-option `err_buf` text in `parse_arguments()`
/// - `options.c:3572-3583` - delete mode variants
/// - `options.c:3590-3591` - `--size-only`
/// - `options.c:3635-3636` - `--ignore-errors`
/// - `options.c:3649-3650` - `--numeric-ids`
/// - `options.c:3652-3653` - `--use-qsort`
/// - `options.c:3485-3488` - `--compress-level=N`
fn apply_long_form_args(
    client_args: &[String],
    config: &mut ServerConfig,
) -> Option<ClientArgRejection> {
    // Positional path args follow the standalone `.` separator. Upstream
    // `glob_expand_module()` consumes them through a different code path, so
    // the daemon's option parser only validates the option region.
    let dot_position = client_args.iter().position(|a| a == ".");

    let mut rejection: Option<ClientArgRejection> = None;
    let mut niceness = core::niceness::PriorityOptions::default();
    let mut niceness_seen = false;
    let mut i = 0;
    while i < client_args.len() {
        let arg = &client_args[i];
        if dot_position.is_some_and(|dot| i >= dot) {
            i += 1;
            continue;
        }
        match arg.as_str() {
            // upstream: options.c:3572-3583 - delete mode variants
            "--delete" | "--delete-during" => {
                config.flags.delete = true;
            }
            // upstream: compat.c:179-181 - set_allow_inc_recurse() keys on
            // delete_before.
            "--delete-before" => {
                config.flags.delete = true;
                config.deletion.delete_before = true;
            }
            "--delete-delay" => {
                config.flags.delete = true;
                config.deletion.late_delete = true;
            }
            // upstream: generator.c:3451 - only --delete-after defers the
            // delete *decision* to after the transfer; --delete-delay decides
            // during the walk (generator.c:412) and defers only the unlink.
            "--delete-after" => {
                config.flags.delete = true;
                config.deletion.late_delete = true;
                config.deletion.delete_after = true;
            }
            "--delete-excluded" => {
                config.flags.delete = true;
            }
            // upstream: options.c:3652-3653 - `if (force_delete) args[ac++] =
            // "--force"`. It is the second term of `int del_opts = delete_mode
            // || force_delete ? DEL_RECURSE : 0` (generator.c:1995/2963), which
            // lets a POPULATED directory obstacle be cleared for an incoming
            // non-directory. The stdio server parser has its own arm
            // (`cli/src/frontend/server/flags.rs`); a daemon receiver reaches
            // this parser instead, so both have to set it.
            "--force" => {
                config.flags.force = true;
            }
            // upstream: options.c:788 - the negation resets the same variable.
            "--no-force" => {
                config.flags.force = false;
            }
            // upstream: options.c:3592-3593 - --stats sets do_stats which causes
            // INFO_STATS to level 2+. Without this flag, the generator does not
            // emit NDX_DEL_STATS during the goodbye phase and the client sender's
            // "Number of deleted files" line stays at zero on daemon uploads.
            "--stats" => {
                config.do_stats = true;
            }
            // upstream: options.c:3590-3591
            "--size-only" => {
                config.file_selection.size_only = true;
            }
            // upstream: options.c:703-705 set am_root to 2, 0 or -1, last one
            // wins; clientserver.c:1242-1243 then treats a client's
            // --fake-super as --super unless the module sets `fake super`.
            "--super" | "--fake-super" => config.super_mode = Some(true),
            "--no-super" => config.super_mode = Some(false),
            // upstream: options.c:3635-3636
            "--ignore-errors" => {
                config.deletion.ignore_errors = true;
            }
            // upstream: options.c:3638-3639
            "--copy-unsafe-links" => {
                config.flags.copy_unsafe_links = true;
            }
            // upstream: options.c:3646-3647
            "--safe-links" => {
                config.flags.safe_links = true;
            }
            // upstream: options.c:3649-3650 - an explicit client --numeric-ids
            // sets `numeric_ids = 1` (drops the wire name-list entirely).
            "--numeric-ids" => {
                config.flags.numeric_ids = core::server::NumericIds::Explicit;
            }
            // upstream: options.c:3725-3726 - `--no-implied-dirs` forwarded to
            // the sender on a pull. The daemon-sender must omit implied parent
            // dirs from the flist at protocol < 30 (flist.c:3081-3084); protocol
            // >= 30 always sends them, flagged (flist.c:2857-2858).
            "--no-implied-dirs" => {
                config.flags.no_implied_dirs = true;
            }
            // upstream: options.c:3652-3653
            "--use-qsort" => {
                config.qsort = true;
            }
            // upstream: options.c:3662-3663
            "--ignore-existing" => {
                config.file_selection.ignore_existing = true;
            }
            // upstream: options.c:3739-3740
            "--existing" => {
                config.file_selection.existing_only = true;
            }
            // upstream: options.c:3604-3607
            "--ignore-missing-args" => {
                config.file_selection.ignore_missing_args = true;
            }
            "--delete-missing-args" => {
                config.file_selection.delete_missing_args = true;
            }
            // upstream: options.c:3700-3708
            "--inplace" => {
                config.write.inplace = true;
            }
            // upstream: options.c:772
            "--no-inplace" => {
                config.write.inplace = false;
            }
            // upstream: options.c:2126-2131 - OPT_APPEND increments append_mode
            // on the server side. A second `--append` (append_mode == 2) is the
            // wire encoding of `--append-verify`; the client never sends the
            // long-form `--append-verify` to a server.
            "--append" => {
                if config.flags.append {
                    config.flags.append_verify = true;
                }
                config.flags.append = true;
            }
            // upstream: options.c:3627-3628
            "--delay-updates" => {
                config.write.delay_updates = true;
            }
            "--delay-symlinks" => {
                config.write.delay_symlinks = true;
            }
            "--no-nice" => {
                niceness.reset();
                niceness_seen = true;
            }
            "--nice" => {
                if let Some(val) = client_args.get(i + 1) {
                    if niceness.parse_into(val).is_err() {
                        rejection.get_or_insert(ClientArgRejection::InvalidValue(format!(
                            "Invalid argument passed to --nice ({val})"
                        )));
                    }
                    niceness_seen = true;
                    i += 1;
                } else {
                    rejection.get_or_insert(ClientArgRejection::InvalidValue(
                        "Invalid argument passed to --nice ()".to_owned(),
                    ));
                }
            }
            // upstream: options.c:3679-3680
            "--fsync" => {
                config.write.fsync = true;
            }
            // upstream: options.c:3745-3746 - --mkpath forwarded to the daemon
            // receiver on a push. Gates dest-arg path creation (main.c:791
            // make_path vs main.c:871 single do_mkdir).
            "--mkpath" => {
                config.flags.mkpath = true;
            }
            "--no-mkpath" => {
                config.flags.mkpath = false;
            }
            // upstream: options.c:671-672 + 2323-2325 - `--old-dirs`/`--old-d`
            // set xfer_dirs=4, resolved to recurse=1 plus an appended `- /*/*`
            // filter. server_options() never forwards these deprecated flags; a
            // client encodes them as `-r` in the compact flag string and sends
            // `- /*/*` over the wire filter list. Consumed here without mkpath
            // semantics so a stray forward is not mistaken for a positional path.
            "--old-dirs" | "--old-d" => {}
            // upstream: options.c:3477-3478 - `if (list_only > 1) args[ac++] =
            // "--list-only"`, forwarded only when the operator asked for a
            // listing explicitly (options.c:861 stores 2, not 1). It reaches
            // whichever end the server plays: a daemon receiver renders the
            // file list without requesting any file, and a daemon sender's
            // flist build descends the named directories instead of listing
            // them as entries.
            "--list-only" => {
                config.flags.list_only = true;
            }
            // upstream: options.c:3482-3483 - a client running `-d --delete`
            // emits `--no-r` so a remote that only got `-d` may still delete.
            // options.c:663 clears the same `recurse` global the compact `r`
            // letter sets, so the negation has to be applied after the flag
            // string has been parsed.
            "--no-r" => {
                config.flags.recursive = false;
            }
            // upstream: options.c:3491-3496 - `preserve_specials` never rides
            // the compact flag string, because `-D` covers devices only. The
            // long form carries it instead: `--no-specials` when devices are
            // preserved but specials are not, `--specials` when specials are
            // preserved without devices (options.c:719-720).
            "--specials" => {
                config.flags.specials = true;
            }
            "--no-specials" => {
                config.flags.specials = false;
            }
            // upstream: options.c:3512-3515 - `--msgs2stderr` /
            // `--no-msgs2stderr` (options.c:650-651) tell the peer where to
            // route its own name and info output.
            "--msgs2stderr" => {
                config.flags.msgs_to_stderr = true;
            }
            "--no-msgs2stderr" => {
                config.flags.msgs_to_stderr = false;
            }
            // upstream: options.c:3629-3630 - `else if (keep_partial &&
            // am_sender)` emits the bare `--partial` (options.c:836) to a
            // server receiver, which then keeps a partially transferred file
            // instead of unlinking it.
            "--partial" => {
                config.flags.partial = true;
            }
            // upstream: options.c:3707-3708 - an `--inplace --sparse` sender
            // emits `--no-W` so the receiver still asks for a delta rather
            // than the whole file. options.c:801 clears the same `whole_file`
            // global the compact `W` letter sets.
            "--no-W" => {
                config.flags.whole_file = false;
            }
            // upstream: options.c:3721-3722 - a `--files-from` transfer with
            // relative paths off emits the long `--no-relative` in place of
            // the compact `R`. options.c:740-741 spell it both ways.
            "--no-relative" | "--no-R" => {
                config.flags.relative = false;
            }
            // upstream: options.c:3731-3734 - `--remove-source-files`, and the
            // deprecated `--remove-sent-files` alias (options.c:785-786), tell
            // a server sender to unlink each source file once the receiver has
            // acknowledged it. Dropping it left the sources in place on every
            // daemon pull that asked for them to be moved.
            "--remove-source-files" | "--remove-sent-files" => {
                config.flags.remove_source_files = true;
                config.flags.remove_sent_files = arg == "--remove-sent-files";
            }
            // upstream: options.c:3739-3740 - `if (preallocate_files &&
            // am_sender)` forwards `--preallocate` (options.c:770) to a server
            // receiver so it fallocate()s each destination file before writing.
            "--preallocate" => {
                config.flags.preallocate = true;
            }
            // upstream: options.c:3742-3743 - `--open-noatime` (options.c:691)
            // is forwarded so the server sender opens source files with
            // O_NOATIME and leaves their access times untouched.
            "--open-noatime" => {
                config.write.open_noatime = true;
            }
            // upstream: options.c:857 - `--backup`; `server_options()` itself sends
            // the compact `b` (options.c:3361).
            "--backup" => {
                config.flags.backup = true;
            }
            // Two-arg options: upstream sends option and value as separate args.
            // upstream: options.c:3682-3689 - reference directories
            "--compare-dest" => {
                if let Some(dir) = client_args.get(i + 1) {
                    config.reference_directories.push(ReferenceDirectory::new(
                        ReferenceDirectoryKind::Compare,
                        std::path::PathBuf::from(dir),
                    ));
                    i += 1;
                }
            }
            "--copy-dest" => {
                if let Some(dir) = client_args.get(i + 1) {
                    config.reference_directories.push(ReferenceDirectory::new(
                        ReferenceDirectoryKind::Copy,
                        std::path::PathBuf::from(dir),
                    ));
                    i += 1;
                }
            }
            "--link-dest" => {
                if let Some(dir) = client_args.get(i + 1) {
                    config.reference_directories.push(ReferenceDirectory::new(
                        ReferenceDirectoryKind::Link,
                        std::path::PathBuf::from(dir),
                    ));
                    i += 1;
                }
            }
            // upstream: options.c:3535-3538 - backup-dir as separate args
            "--backup-dir" => {
                config.flags.backup = true;
                if let Some(dir) = client_args.get(i + 1) {
                    config.backup_dir = Some(dir.into());
                    i += 1;
                }
            }
            // upstream: options.c:3542-3543 - suffix
            // When --backup-dir is specified without explicit --suffix,
            // upstream changes the default suffix from "~" to "" and sends
            // --suffix as a two-arg form (not --suffix=VALUE).
            "--suffix" | "--backup-suffix" => {
                if let Some(suffix) = client_args.get(i + 1) {
                    config.backup_suffix = Some(suffix.to_owned());
                    i += 1;
                }
            }
            // upstream: options.c:3674-3676 - temp-dir as separate args
            "--temp-dir" => {
                if let Some(dir) = client_args.get(i + 1) {
                    config.temp_dir = Some(std::path::PathBuf::from(dir));
                    i += 1;
                }
            }
            // upstream: options.c:3622-3626 - `if (partial_dir && am_sender)`
            // emits `--partial-dir` and its value as two argv entries via
            // `safe_arg("", partial_dir)`, then `--delay-updates` when that is
            // also active. The receiving side stages each incoming temp file
            // through this directory and looks there for a resume basis
            // (`cleanup.c:handle_partial_dir`), so a daemon that consumes the
            // adjacent `--delay-updates` but drops this value honours the
            // staging request with nowhere to stage.
            "--partial-dir" => {
                if let Some(dir) = client_args.get(i + 1) {
                    config.partial_dir = Some(std::path::PathBuf::from(dir));
                    config.has_partial_dir = true;
                    i += 1;
                }
            }
            // upstream: options.c:3548-3553 - --compress-choice, --new-compress, --old-compress
            "--new-compress" => {
                config.flags.compress = true;
                if config.connection.compression_level.is_none() {
                    config.connection.compression_level =
                        Some(compress::zlib::CompressionLevel::Default);
                }
            }
            "--old-compress" => {
                config.flags.compress = true;
                if config.connection.compression_level.is_none() {
                    config.connection.compression_level =
                        Some(compress::zlib::CompressionLevel::Default);
                }
            }
            _ => {
                // upstream: options.c:3552-3553 - --compress-choice=ALGO
                if let Some(_choice) = arg
                    .strip_prefix("--compress-choice=")
                    .or_else(|| arg.strip_prefix("--zc="))
                {
                    // Mark compression as active. The actual algorithm is parsed
                    // later from client_args in run_server_with_handshake().
                    config.flags.compress = true;
                    if config.connection.compression_level.is_none() {
                        config.connection.compression_level =
                            Some(compress::zlib::CompressionLevel::Default);
                    }
                // upstream: options.c:3485-3488 - the raw, unclamped level;
                // token.c:55 init_compression_level() clamps it per codec.
                } else if let Some(level_str) = arg.strip_prefix("--compress-level=") {
                    if let Ok(level) = level_str.parse::<i32>() {
                        config.connection.compression_level =
                            Some(compress::zlib::CompressionLevel::from_signed(level));
                    }
                // upstream: options.c:3562-3567 - a client's `--max-delete=0`
                // arrives as `--max-delete=-1`, and options.c:2759-2762 reads
                // any negative value as "no deletions".
                } else if let Some(val) = arg.strip_prefix("--max-delete=") {
                    if let Ok(n) = val.parse::<i64>() {
                        config.deletion.max_delete = Some(u64::try_from(n).unwrap_or(0));
                    }
                // upstream: options.c:3568-3571 - `server_options()` forwards
                // `--min-size`/`--max-size` (as one `--opt=VALUE` token, see
                // safe_arg() at options.c:3246) only when the local end is
                // the sender, i.e. only to a daemon that is RECEIVING a push.
                // That is the one direction where the filter runs on the
                // daemon: enforcement lives in the generator
                // (generator.c:2562-2577), which is the receiving side. A
                // dropped value therefore lets a push deposit exactly the
                // files the client asked to exclude.
                } else if let Some(val) = arg.strip_prefix("--max-size=") {
                    match parse_transfer_size_limit("max-size", val) {
                        Ok(limit) => config.file_selection.max_file_size = Some(limit),
                        Err(message) => {
                            rejection.get_or_insert(ClientArgRejection::InvalidValue(message));
                        }
                    }
                } else if let Some(val) = arg.strip_prefix("--min-size=") {
                    match parse_transfer_size_limit("min-size", val) {
                        Ok(limit) => config.file_selection.min_file_size = Some(limit),
                        Err(message) => {
                            rejection.get_or_insert(ClientArgRejection::InvalidValue(message));
                        }
                    }
                // upstream: options.c:2400-2406 - `server_options()` forwards
                // `--max-alloc` (options.c:3599-3600) and the daemon runs the
                // SAME `parse_arguments()` block the client does, so a peer
                // value is both applied and refused there. The daemon decodes
                // the client argv here rather than through the `--server` argv
                // parser, so it needs its own arm; both call the one shared
                // rule in `protocol::max_alloc`.
                //
                // Without this arm the option fell off the end of the chain and
                // was SILENTLY IGNORED, so a forwarded `--max-alloc=0` would
                // never be resolved to this side's own ceiling.
                } else if let Some(val) = arg.strip_prefix("--max-alloc=") {
                    match parse_max_alloc_limit(val) {
                        // upstream: util2.c:75 - the rewritten `max_alloc`
                        // global is what my_alloc() consults, so applying it is
                        // the whole point of parsing it.
                        Ok(limit) => ::protocol::set_max_alloc(limit),
                        Err(message) => {
                            rejection.get_or_insert(ClientArgRejection::InvalidValue(message));
                        }
                    }
                // upstream: options.c:3609-3613 - server_options() forwards `--modify-window=NUM`.
                // The daemon receiver's quick-check honours it via same_time() so
                // files within the window are not needlessly re-transferred.
                } else if let Some(val) = arg.strip_prefix("--modify-window=") {
                    if let Ok(n) = val.trim_start_matches('+').parse::<i64>() {
                        config.file_selection.modify_window =
                            ::metadata::ModifyWindow::from_secs(n);
                    }
                // upstream: options.c:3517-3518 - the client forwards the block
                // size as a standalone `-B%u` token, and options.c:2076-2086
                // parses it back into the same `block_size` global. The daemon
                // decodes the client argv here rather than through the
                // `--server` argv parser, so it needs its own arm; both call the
                // one shared bound check.
                } else if let Some(val) = arg
                    .strip_prefix("-B")
                    .or_else(|| arg.strip_prefix("--block-size="))
                {
                    if let Ok(size) = parse_block_size_arg(val, config.protocol) {
                        config.block_size = size;
                    }
                // upstream: options.c:3609-3610 - a negative modify_window is
                // forwarded via the short `-@%d` spelling (e.g. `-@-1`) for
                // nanosecond-exact comparison (util1.c:1869-1875 `same_time()`).
                } else if let Some(val) = arg.strip_prefix("-@") {
                    if let Ok(n) = val.parse::<i64>() {
                        config.file_selection.modify_window =
                            ::metadata::ModifyWindow::from_secs(n);
                    }
                // Fallback: =value format for reference directories and backup options.
                // Handles both upstream (two-arg) and legacy (=value) formats.
                } else if let Some(dir) = arg.strip_prefix("--backup-dir=") {
                    config.flags.backup = true;
                    config.backup_dir = Some(dir.into());
                } else if let Some(suffix) = arg.strip_prefix("--suffix=") {
                    config.backup_suffix = Some(suffix.to_owned());
                } else if let Some(suffix) = arg.strip_prefix("--backup-suffix=") {
                    config.backup_suffix = Some(suffix.to_owned());
                } else if let Some(dir) = arg.strip_prefix("--link-dest=") {
                    config.reference_directories.push(ReferenceDirectory::new(
                        ReferenceDirectoryKind::Link,
                        std::path::PathBuf::from(dir),
                    ));
                } else if let Some(dir) = arg.strip_prefix("--compare-dest=") {
                    config.reference_directories.push(ReferenceDirectory::new(
                        ReferenceDirectoryKind::Compare,
                        std::path::PathBuf::from(dir),
                    ));
                } else if let Some(dir) = arg.strip_prefix("--copy-dest=") {
                    config.reference_directories.push(ReferenceDirectory::new(
                        ReferenceDirectoryKind::Copy,
                        std::path::PathBuf::from(dir),
                    ));
                } else if let Some(dir) = arg.strip_prefix("--temp-dir=") {
                    config.temp_dir = Some(std::path::PathBuf::from(dir));
                } else if let Some(dir) = arg.strip_prefix("--partial-dir=") {
                    config.partial_dir = Some(std::path::PathBuf::from(dir));
                    config.has_partial_dir = true;
                } else if let Some(path) = arg.strip_prefix("--files-from=") {
                    config.file_selection.files_from_path = Some(path.to_owned());
                // upstream: options.c:3656-3660 - --usermap=SPEC / --groupmap=SPEC.
                // After unbackslash_arg / secluded-args delivery the spec arrives
                // verbatim (`*:1234` wildcards intact) so we hand it directly to
                // the metadata parser. Without this step the daemon-mode receiver
                // would silently discard `--groupmap` / `--usermap` and the
                // wildcard would never take effect on the destination - the
                // regression captured by upstream's daemon-groupmap-wild test.
                //
                // upstream: uidlist.c:parse_name_map() parses the spec.
                // A malformed spec leaves the field unset rather than aborting
                // the session because upstream's daemon path falls through to
                // its default id-mapping when parsing fails and the receiver
                // still completes the transfer with unmapped ids.
                } else if let Some(spec) = arg.strip_prefix("--usermap=") {
                    if let Ok(mapping) = ::metadata::UserMapping::parse(spec) {
                        config.user_mapping = Some(mapping);
                    }
                } else if let Some(spec) = arg.strip_prefix("--groupmap=") {
                    if let Ok(mapping) = ::metadata::GroupMapping::parse(spec) {
                        config.group_mapping = Some(mapping);
                    }
                // upstream: options.c:3545-3546 - `safe_arg("--checksum-choice",
                // checksum_choice)` forwards the raw spec, and compat.c:550
                // then makes it load-bearing on the WIRE: the checksum vstring
                // is sent only `if (!checksum_choice)`. A daemon that drops the
                // option sends a list its peer never reads, so the exchange
                // desyncs - the failure `negotiate.rs:335-343` already warns
                // about for the reverse direction.
                } else if let Some(spec) = arg.strip_prefix("--checksum-choice=") {
                    match parse_transfer_checksum_choice(spec) {
                        Ok(algorithm) => {
                            config.checksum_choice = Some(algorithm);
                            // upstream: checksum.c:636-639 - the daemon's
                            // sender refuses a `none` file sum under
                            // `--checksum` exactly as an rsh server does.
                            config.file_checksum_choice =
                                ::protocol::ChecksumAlgorithm::parse_file_choice(spec)
                                    .ok()
                                    .flatten();
                        }
                        Err(message) => {
                            rejection.get_or_insert(ClientArgRejection::InvalidValue(message));
                        }
                    }
                // upstream: options.c:3616-3619 - `--checksum-seed=%d` is
                // forwarded from an `int` global (options.c:913 is POPT_ARG_INT),
                // and compat.c:848-850 has the SERVER pick the seed and write it
                // on the wire. Dropping the value made `--checksum-seed` a no-op
                // over a daemon while it worked over a remote shell.
                //
                // Parsed as `i32`, because that is the width upstream prints
                // from and the width `write_seed` puts back on the wire; a
                // `u32`-only parse would reject the negative values upstream's
                // `%d` can emit.
                } else if let Some(seed) = arg.strip_prefix("--checksum-seed=") {
                    if let Ok(value) = seed.trim().parse::<i32>() {
                        config.checksum_seed = Some(value);
                    }
                } else if let Some(val) = arg.strip_prefix("--nice=") {
                    if niceness.parse_into(val).is_err() {
                        rejection.get_or_insert(ClientArgRejection::InvalidValue(format!(
                            "Invalid argument passed to --nice ({val})"
                        )));
                    }
                    niceness_seen = true;
                } else if arg == "--from0" {
                    // upstream: options.c:866 - --from0 sets NUL-delimited mode
                    // for --files-from content read from the protocol stream.
                    config.file_selection.from0 = true;
                // upstream: options.c:850-851 - --log-format is the deprecated
                // alias for --out-format. The server parses it to set
                // stdout_format_has_i (options.c:2967-2978): `%i` sets has_i = 1
                // (itemize significant items) and `%I` sets has_i = 2, the `-ii`
                // level that also itemizes unchanged entries. The client
                // forwards `--log-format=%i%I` for `-ii` (options.c:3500-3509).
                } else if let Some(fmt) = arg
                    .strip_prefix("--log-format=")
                    .or_else(|| arg.strip_prefix("--out-format="))
                {
                    config.flags.info_flags.log_format = true;
                    if fmt.contains("%i") {
                        config.flags.info_flags.itemize = true;
                        // The same variable gates the receiver's `created
                        // directory` notices (main.c:795, :882).
                        config.flags.info_flags.out_format_forwards_i = true;
                    }
                    if fmt.contains("%I") {
                        config.flags.info_flags.itemize_unchanged = true;
                    }
                // `--only-write-batch` is NOT client-only: it rides the same
                // popt table the daemon runs (`options.c:864` -
                // `{"only-write-batch", 0, POPT_ARG_STRING, &batch_name,
                // OPT_ONLY_WRITE_BATCH, ...}`, whose case at
                // `options.c:2060-2062` sets `write_batch = -1`), and a
                // conforming client emits it at `options.c:3586-3587`
                // (`if (write_batch < 0) args[ac++] = "--only-write-batch=X"`).
                // The server-side reset at `options.c:2692-2704` that prints
                // "ignoring --write-batch option sent to server" fires only for
                // `write_batch > 0 || read_batch`, so `write_batch = -1`
                // survives on the daemon. Refusing it turned away upstream
                // 3.5.0 with `@ERROR: unrecognized option (in daemon mode)`.
                //
                // The value is upstream's literal placeholder `X`, never a real
                // path: `main.c:2156` gates `open_batch_files()` on `!am_server`,
                // so the daemon never opens a batch file. What it must take from
                // the flag is the mode switch - `clientserver.c:1235`
                // `if (write_batch < 0) dry_run = 1` - and the receiver body at
                // `receiver.c:1081-1087`, which logs the item and writes nothing
                // while the generator still sends real block checksums.
                //
                // Gated on the receiver role because `server_options()` emits the
                // token only inside its `am_sender` block, so a daemon serving a
                // pull never sees it. This mirrors the sibling `--server` argv
                // parser (`cli/src/frontend/server/run.rs`).
                } else if arg
                    .split('=')
                    .next()
                    .is_some_and(|name| name == "--only-write-batch")
                {
                    if config.role == ServerRole::Receiver {
                        config.flags.only_write_batch = true;
                        config.flags.dry_run = true;
                    }
                } else if rejection.is_none() && is_client_only_flag_reaching_daemon(arg) {
                    // upstream: an option `parse_arguments()` cannot accept
                    // fails the parse (options.c:2379-2382) and `rsync_module()`
                    // reports it and exits (clientserver.c:1299-1312). The
                    // `(in daemon mode)` wording is borrowed from upstream's
                    // `--daemon` command-line parser (options.c:1833-1838). This
                    // fail-loud surface covers batch-family flags that the
                    // client-side sanitiser should have stripped, replacing a
                    // silent connection close mid file-list with an explicit
                    // `@ERROR` frame plus non-zero exit.
                    rejection = Some(ClientArgRejection::Unrecognized(arg.clone()));
                }
            }
        }
        i += 1;
    }

    if rejection.is_none()
        && niceness_seen
        && let Err(message) = niceness.check_daemon_request()
    {
        rejection = Some(ClientArgRejection::InvalidValue(message.to_owned()));
    }

    rejection
}

/// Applies validated `--nice` / `--no-nice` settings from client args in daemon mode.
fn apply_daemon_niceness(client_args: &[String]) {
    let dot_position = client_args.iter().position(|a| a == ".");
    let mut niceness = core::niceness::PriorityOptions::default();
    let mut seen = false;
    let mut i = 0;
    while i < client_args.len() {
        let arg = &client_args[i];
        if dot_position.is_some_and(|dot| i >= dot) {
            break;
        }
        if arg == "--no-nice" {
            niceness.reset();
            seen = true;
        } else if arg == "--nice" {
            if let Some(val) = client_args.get(i + 1) {
                let _ = niceness.parse_into(val);
                seen = true;
                i += 1;
            }
        } else if let Some(val) = arg.strip_prefix("--nice=") {
            let _ = niceness.parse_into(val);
            seen = true;
        }
        i += 1;
    }
    if seen {
        niceness.apply_local(core::niceness::ProcessRole::Daemon);
    }
}

/// Why a client argument aborts the session instead of being applied.
///
/// Upstream reaches these two outcomes through the same `parse_arguments()`
/// failure return, but by different routes and with different text, so the
/// daemon needs to tell them apart to report either one faithfully.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClientArgRejection {
    /// A client-only flag (the write/read-batch family) reached the daemon.
    ///
    /// upstream: `parse_arguments()` rejects the option (`options.c:2379-2382`)
    /// and `rsync_module()` reports it via `option_error()`
    /// (`clientserver.c:1299-1312`). The `(in daemon mode)` text used for it
    /// comes from the `--daemon` command-line parser (`options.c:1833-1838`).
    Unrecognized(String),
    /// A recognised option carried a value upstream's own parser rejects.
    ///
    /// The payload is the message verbatim, already in upstream's
    /// `--%s=%s is %s` shape (`options.c:1364`).
    InvalidValue(String),
}

/// Resolves the TRANSFER half of a `--checksum-choice=SPEC` value.
///
/// upstream: `checksum.c:214-220 parse_checksum_choice()` - the spec is split on
/// its first `,`; the part before names the transfer sum and the part after
/// names the whole-file sum, and without a comma both take the same name. Only
/// the transfer sum reaches the wire negotiation, which is the single thing
/// `ServerConfig::checksum_choice` feeds; the file half is read separately by
/// `ChecksumAlgorithm::parse_file_choice`.
///
/// upstream: `checksum.c:145-178 parse_csum_name()` - a missing name or the
/// case-insensitive literal `auto` resolves to md5 rather than being an error,
/// and any other unknown name aborts with `RERR_UNSUPPORTED`. oc's client
/// resolves `auto` the same way before forwarding
/// (`core::client::config::enums::checksum::transfer_protocol_override`), so
/// both ends land on the same algorithm and skip the vstring exchange together.
fn parse_transfer_checksum_choice(spec: &str) -> Result<::protocol::ChecksumAlgorithm, String> {
    let transfer = spec.split(',').next().unwrap_or(spec);
    if transfer.is_empty() || transfer.eq_ignore_ascii_case("auto") {
        return Ok(::protocol::ChecksumAlgorithm::MD5);
    }
    ::protocol::ChecksumAlgorithm::parse(transfer)
        // upstream: checksum.c:174 - `"unknown checksum name: %s\n"`.
        .map_err(|_| format!("unknown checksum name: {transfer}"))
}

/// Parses a `--max-size`/`--min-size` value the way upstream's popt case does.
///
/// upstream: `options.c:2089-2098` - both options call
/// `parse_size_arg(arg, 'b', "<name>", 0, -1, False)`, and a failure aborts
/// option parsing rather than falling back to a default. Ignoring a bad value
/// here would re-open the very hole this arm closes: the option would be
/// dropped, silently, on a peer-supplied argument.
fn parse_transfer_size_limit(opt_name: &str, value: &str) -> Result<u64, String> {
    // upstream: options.c:1276 + :1338-1340 - with max_value = -1 (what :2090
    // and :2096 pass) the ceiling is `(ssize_t)(SIZE_MAX / 2)`, and the range
    // check runs against the `double` returned by strtod with a STRICT
    // `dsize >= size_max` clause. `(double)(SIZE_MAX / 2)` rounds to 2^63, so
    // the boundary is 2^63 in DOUBLE space, not in integer space.
    //
    // Measured against real rsync 3.5.1: the largest accepted value is
    // 9223372036854774784 (2^63 - 1024, the greatest double below 2^63), while
    // 9223372036854775807 (`i64::MAX`) is already reported "too large".
    // Comparing as integers would accept a band of values upstream refuses,
    // so the comparison is kept in `f64` deliberately.
    const SIZE_MAX_AS_DOUBLE: f64 = (i64::MAX as u64 + 1) as f64;

    match ::core::bandwidth::parse_size_arg(value, b'b') {
        Ok(parsed) if parsed.bytes as f64 >= SIZE_MAX_AS_DOUBLE => {
            Err(size_arg_error(opt_name, value, "too large"))
        }
        Ok(parsed) => {
            u64::try_from(parsed.bytes).map_err(|_| size_arg_error(opt_name, value, "too large"))
        }
        Err(::core::bandwidth::SizeArgError::Invalid) => {
            Err(size_arg_error(opt_name, value, "invalid"))
        }
        Err(::core::bandwidth::SizeArgError::TooLarge) => {
            Err(size_arg_error(opt_name, value, "too large"))
        }
    }
}

/// Parses a peer-forwarded `--max-alloc` value into a byte ceiling.
///
/// upstream: `options.c:2400-2406` - `parse_size_arg(max_alloc_arg, 'B',
/// "max-alloc", 1024*1024, -1, True)` followed by the zero refusal. The value
/// RULES live in `protocol::max_alloc` because the client's own CLI applies
/// exactly the same ones; only the front-end parse is restated here, since this
/// parser reads raw wire strings rather than an `OsStr` argv.
fn parse_max_alloc_limit(value: &str) -> Result<usize, String> {
    // upstream: options.c:2401 passes def_suf 'B'.
    let bytes = match ::core::bandwidth::parse_size_arg(value, b'B') {
        Ok(parsed) => u64::try_from(parsed.bytes).unwrap_or(u64::MAX),
        Err(::core::bandwidth::SizeArgError::Invalid) => {
            return Err(size_arg_error("max-alloc", value, "invalid"));
        }
        Err(::core::bandwidth::SizeArgError::TooLarge) => {
            return Err(size_arg_error("max-alloc", value, "too large"));
        }
    };

    let limit = ::protocol::max_alloc::validate_max_alloc(bytes, value)?;
    usize::try_from(limit).map_err(|_| size_arg_error("max-alloc", value, "too large"))
}

/// Renders upstream's size-argument failure text.
///
/// upstream: `options.c:1364` - `snprintf(err_buf, .., "--%s=%s is %s",
/// opt_name, size_arg, err)`. The `(max: N)` suffix upstream appends at
/// `:1365-1367` applies only when the option declares a bound; `--max-size`
/// and `--min-size` pass `max_value = -1`, so no suffix is emitted.
fn size_arg_error(opt_name: &str, value: &str, reason: &str) -> String {
    format!("--{opt_name}={value} is {reason}")
}

/// Reports whether `arg` is a client-only flag that should never reach the
/// daemon.
///
/// `--write-batch` and `--read-batch` set up local batch-file recording or
/// replay on the CLIENT side only. Upstream `options.c:server_options()`
/// deliberately omits them from the argv sent to the server. Encountering one
/// here means the client-side sanitiser failed - the previous behaviour was a
/// silent connection close in the middle of file-list framing. Surface this as
/// a Rule-12 fail-loud `@ERROR` instead.
///
/// `--only-write-batch` is deliberately NOT in this set: upstream emits it to
/// the server on purpose (`options.c:3586-3587`) and keeps `write_batch = -1`
/// there, so it is handled as a real option by the caller.
///
/// Both bare-flag (`--write-batch`) and key=value (`--write-batch=PATH`)
/// forms are detected.
///
/// # Upstream Reference
///
/// - `options.c:862-863` - `read-batch` and `write-batch` popt entries
/// - `options.c:2692-2704` - the server-side reset that fires for
///   `write_batch > 0 || read_batch`
/// - `options.c:2379-2382` - unknown-option `err_buf` text in `parse_arguments()`
fn is_client_only_flag_reaching_daemon(arg: &str) -> bool {
    let bare = arg.split('=').next().unwrap_or(arg);
    matches!(bare, "--write-batch" | "--read-batch")
}
