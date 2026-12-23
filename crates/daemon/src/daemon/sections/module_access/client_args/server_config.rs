// Construction of the `ServerConfig` from the parsed client arguments: server
// role detection, per-module output-verbosity limiting, and the main
// `build_server_config` assembly that wires module directives into the config.
/// Determines the server role based on client arguments.
///
/// The `--sender` flag indicates that the SERVER should act as sender (Generator).
/// When absent, the SERVER should act as receiver (Receiver).
fn determine_server_role(client_args: &[String]) -> ServerRole {
    if client_args.iter().any(|arg| arg == "--sender") {
        ServerRole::Generator
    } else {
        ServerRole::Receiver
    }
}

/// Caps the client's requested verbosity at the module's `max verbosity`,
/// yielding the effective per-connection output level.
///
/// This limits the LEVEL only: the client's option string is never rewritten,
/// so the `-e.<caps>` capability payload it carries reaches the capability
/// decoder byte-for-byte.
///
/// upstream: clientserver.c:1232 `limit_output_verbosity(lp_max_verbosity(module_id))`
/// runs after `parse_arguments()` and only lowers the entries of the
/// `info_levels[]` / `debug_levels[]` output arrays (options.c:546-572); it
/// leaves `verbose` and the parsed argv untouched. A `level` above
/// `MAX_VERBOSITY` returns early (options.c:551-552), applying no limit at all.
fn limit_output_verbosity(requested: u8, max_verbosity: i32) -> u8 {
    if max_verbosity > i32::from(logging::MAX_VERBOSITY) {
        return requested;
    }
    let max = u8::try_from(max_verbosity).unwrap_or(0);
    requested.min(max)
}

/// Applies the module's `max verbosity` to a freshly parsed [`ServerConfig`]
/// and returns the effective output level.
///
/// The requested level is whatever `ParsedServerFlags` counted, and that scan
/// stops at the `-e` capability separator, so the `v` that
/// `maybe_add_e_option()` (options.c:3232) always appends inside `-e.<caps>` is
/// never mistaken for a `-v`. That letter is the client's
/// `CF_VARINT_FLIST_FLAGS` / negotiated-strings advertisement
/// (compat.c:750-753); upstream's popt hands everything after `-e` to
/// `shell_cmd` (options.c:837 `{"rsh", 'e', POPT_ARG_STRING, &shell_cmd, ...}`)
/// and only ever `strchr`es it, so nothing here may read it as option letters
/// and nothing may rewrite it - `cfg.flag_string` stays byte-identical to what
/// the client sent.
///
/// `cfg.flags` is capped alongside the returned level because oc gates some
/// server-side output on the flags rather than on the thread-local
/// `logging::VerbosityConfig`, while upstream's single capped `info_levels[]`
/// array governs every output decision.
fn apply_output_verbosity_limit(cfg: &mut ServerConfig, max_verbosity: i32) -> u8 {
    let level = limit_output_verbosity(cfg.flags.verbose_level, max_verbosity);
    cfg.flags.verbose_level = level;
    cfg.flags.verbose = level > 0;
    level
}

/// Applies the `--info=` / `--debug=` words in the client's argv (the client
/// forwards `--info=`; `--debug=` arrives only via `-M`) to this
/// worker's output levels, then clamps them to the module's `max verbosity`.
///
/// upstream: clientserver.c:1164 parses the client argv with
/// `parse_arguments()`, whose `OPT_INFO` / `OPT_DEBUG` arms feed
/// `parse_output_words()` (options.c:1883-1891); as a server it tolerates
/// words it does not know (options.c:484 `!am_server`). clientserver.c:1223
/// then runs `limit_output_verbosity()`, which caps every level - explicit
/// words included - at what the module's `max verbosity` allows.
fn apply_forwarded_output_words(client_args: &[String], max_verbosity: i32) -> bool {
    for arg in client_args {
        if let Some(words) = arg.strip_prefix("--debug=") {
            for word in words.split(',').filter(|w| !w.is_empty()) {
                let _ = logging::apply_debug_flag(word);
            }
        } else if let Some(words) = arg.strip_prefix("--info=") {
            for word in words.split(',').filter(|w| !w.is_empty()) {
                let _ = logging::apply_info_flag(word);
            }
        }
    }
    // upstream: clientserver.c:1226-1230 - remember an explicit deletion
    // output request before `max verbosity` clamps `INFO_DEL`; the
    // `stdout_format` that `INFO_GTE(NAME, 1)` sets (options.c:2576-2579) is
    // likewise fixed before the clamp.
    let deletions_requested = logging::info_gte(logging::InfoFlag::Del, 1)
        || logging::info_gte(logging::InfoFlag::Name, 1);
    logging::limit_output_verbosity(max_verbosity);
    deletions_requested
}
/// Applies module directives that force transfer-time behavior onto the
/// per-session [`ServerConfig`], mirroring the daemon-only overrides upstream
/// applies in `rsync_module()` after the client argv is parsed.
///
/// - `ignore errors = yes` forces error-tolerant deletion regardless of the
///   client's flags. upstream: clientserver.c:1197-1198 -
///   `if (lp_ignore_errors(module_id)) ignore_errors = 1;`.
/// - `numeric ids` forces `numeric_ids = -1` for the session. upstream:
///   clientserver.c:1283-1286 -
///   `if (!numeric_ids && (use_chroot ? lp_numeric_ids(module_id) != False &&
///   !*lp_name_converter(module_id) : lp_numeric_ids(module_id) == True))
///   numeric_ids = -1;`. The directive is a BOOL3 tri-state: under chroot an
///   unset OR yes value forces it on (unless a `name converter` maps names
///   inside the chroot), because there is no `/etc/passwd` in the chroot;
///   without chroot only an explicit yes forces it, and an explicit no is
///   never overridden. It is forced only when the client did not already
///   request it. Upstream sets the sentinel `-1` (not `1`) so the uid/gid
///   name-list stays on the wire; oc mirrors that with
///   `NumericIds::DaemonForced`, distinct from the client's explicit
///   `NumericIds::Explicit` which also drops the wire list.
fn apply_module_transfer_directives(module: &ModuleDefinition, cfg: &mut ServerConfig) {
    // upstream: clientserver.c:825 `module_id = i` - selecting a module makes
    // `module_id >= 0` for the rest of the server process, and that is the sole
    // condition under which `full_fname()` (util1.c:1548-1550) appends
    // ` (in MODULE)` after the closing quote of every path it renders into an
    // error or warning. Record the name so the transfer layer reproduces it.
    cfg.connection.daemon_module = Some(module.name.clone());

    // upstream: clientserver.c:904-922,1059 - `module_chdir` is the normalized
    // module path and the server `chdir()`s into it before serving, which is
    // why `full_fname()` (util1.c:1543) only ever prints the part of a path
    // below `module_dirlen`. oc-rsync keeps absolute paths, so record the root
    // and let the transfer layer strip it.
    cfg.connection.daemon_module_root = Some(module.path.clone());

    // upstream: syscall.c:139-144 `symlink_optout_allowed()` - the `am_daemon`
    // arm is `module_id >= 0 && lp_insecure_links(module_id)`, so the opt-out
    // is a property of the SERVED MODULE and never of the forwarded argv.
    // Recording it on the connection is what makes it per-connection: upstream
    // forks a child per connection, so its global is already private, while oc
    // serves every connection on a worker thread of one process. Left in a
    // global, a module with `insecure links = yes` switches off the
    // confinement of a concurrent connection to a module that never opted out.
    cfg.connection.daemon_insecure_links = module.insecure_links;
    // The oc-only `parallel delta scan` module switch: the client never
    // forwards --parallel-delta-scan, so the daemon decides for its sender.
    cfg.flags.parallel_delta_scan = module.parallel_delta_scan;

    // upstream: clientserver.c:1197-1198
    if module.ignore_errors {
        cfg.deletion.ignore_errors = true;
    }

    // upstream: clientserver.c:1292-1295
    //   if (!numeric_ids
    //    && (use_chroot ? lp_numeric_ids(module_id) != False
    //                       && !*lp_name_converter(module_id)
    //                   : lp_numeric_ids(module_id) == True))
    //       numeric_ids = -1;
    //
    // `numeric ids` is a BOOL3: `None` = unset, `Some(true)` = True,
    // `Some(false)` = False. Under chroot an unset OR yes value (`!= False`)
    // forces numeric ids on - inside the chroot there is no `/etc/passwd`, so
    // name<->id resolution is impossible - unless a `name converter` maps names
    // inside the chroot. Without chroot only an explicit yes (`== True`) forces
    // it. An explicit no (`Some(false)`) is never overridden. The daemon-forced
    // `-1` state suppresses local name resolution but keeps the uid/gid name-
    // list on the wire (`numeric_ids <= 0`), so a real upstream client whose
    // own `numeric_ids` is `0` still has its transmitted list consumed.
    let module_forces_numeric_ids = if module.use_chroot {
        module.numeric_ids != Some(false) && module.name_converter.is_none()
    } else {
        module.numeric_ids == Some(true)
    };
    if cfg.flags.numeric_ids.is_off() && module_forces_numeric_ids {
        cfg.flags.numeric_ids = core::server::NumericIds::DaemonForced;
    }

    // upstream: clientserver.c:1175-1177 - `open noatime` (a BOOL3,
    // daemon-parm.txt:70) keeps the client's choice while unset and replaces it
    // when set, so an explicit no also clears a client's --open-noatime.
    if let Some(open_noatime) = module.open_noatime {
        cfg.write.open_noatime = open_noatime;
    }

    // oc-only: the daemon's own startup policy, never the client's.
    cfg.write.zero_copy_policy = module.zero_copy_policy;
}

/// Builds the server configuration from client arguments.
///
/// `module` is the module as the transfer is served (its path may be `.`);
/// `served_root` is the session's one record of upstream's `module_dir`, the
/// real path that peer-supplied operator paths are sanitized against and that
/// every diagnostic strips.
///
/// Returns the configuration on success, or sends an error and returns `None`.
/// The diagnostic route a daemon's transfer runs with.
///
/// upstream: clientserver.c:1181-1182 - a daemon not run over a remote shell
/// (`am_daemon > 0`) has no stderr the client can see, so it frames every
/// line; a remote-shell daemon keeps the client's forwarded `--msgs2stderr` /
/// `--no-msgs2stderr` (options.c:619-620), the last one winning, and otherwise
/// the default.
fn daemon_message_route(remote_shell: bool, client_args: &[String]) -> Option<MessageRoute> {
    if !remote_shell {
        return Some(MessageRoute::Frames);
    }
    client_args
        .iter()
        .rev()
        .find_map(|arg| MessageRoute::from_server_flag(arg))
}

fn build_server_config(
    ctx: &mut ModuleRequestContext<'_>,
    client_args: &[String],
    unsorted_flist: bool,
    module: &ModuleRuntime,
    served_root: &core::server::ServedRoot,
    protocol_version: Option<ProtocolVersion>,
) -> io::Result<Option<ServerConfig>> {
    let role = determine_server_role(client_args);
    let chmod_sender = role == ServerRole::Generator;

    let flag_string = client_args
        .iter()
        .find(|arg| arg.starts_with('-') && !arg.starts_with("--"))
        .cloned()
        .unwrap_or_default();

    // upstream: io.c:1530 + util1.c:884 (glob_expand_module) - receivers
    // resolve their destination by joining the module path with the client's
    // module-relative tail (e.g. `upload/realdir/` -> module + `realdir/`).
    // Senders (pull requests) split each positional the same way so the
    // sender's per-source `dir/fn` (flist.c:2850-2861) walks the requested
    // sub-tree instead of the entire module root. The original argv[0] is
    // always the module root; legacy tests that push straight into the module
    // root keep that behaviour.
    // Both resolvers are total: they collapse `..` the way upstream's
    // `sanitize_path` does at depth 0, so no traversing SPELLING survives and
    // there is no "resolves outside module root" rejection to represent.
    // Upstream has no such daemon error either - a traversing tail is
    // rewritten and served (util1.c:1283).
    // ⚠ Total is not confined. The collapse is a string operation and says
    // nothing about where the path resolves; a symlink beneath the module root
    // still points wherever it points. Resolved containment is enforced where
    // the syscalls are issued - the confined source open and the file-list
    // scan anchored on the transfer's confinement root - not by these
    // resolvers.
    // upstream: options.c:2466-2469 - the daemon sanitizes EVERY positional with
    // `SP_KEEP_DOT_DIRS`, and `util1.c:1238` then reduces that flag to
    // `drop_dot_dirs = !relative_paths`. The axis is the transfer's `--relative`
    // (`options.c:2890` packs it into the compact argstr as `R`), not the role
    // and not the daemon-ness, so it is decided once here and handed to both
    // resolvers. `ParsedServerFlags::parse` is the single decoder of that
    // string - it already stops at the `-e` capability separator, so a
    // capability letter can never be misread as `-R`. A malformed string is
    // reported by `from_flag_string_and_args` below; treat it as non-relative
    // here rather than duplicating the diagnostic.
    let relative_paths =
        core::server::ParsedServerFlags::parse(&flag_string).is_ok_and(|parsed| parsed.relative);
    // The operands are spelled as a user would write them. `/`, `/.` and `/./`
    // are markers in that spelling and ordinary characters in a literal path;
    // the transfer converts the operand once it has read them.
    let module_path = fast_io::plain_path(&module.path);
    let positional_args: Vec<OsString> = if role == ServerRole::Receiver {
        let dest = resolve_receiver_dest(&module_path, client_args, &module.name, relative_paths);
        vec![OsString::from(dest.as_os_str())]
    } else {
        resolve_sender_sources(&module_path, client_args, &module.name, relative_paths)
            .into_iter()
            .map(|p| OsString::from(p.as_os_str()))
            .collect()
    };

    match ServerConfig::from_flag_string_and_args(role, flag_string, positional_args) {
        Ok(mut cfg) => {
            // upstream: clientserver.c:1232 `limit_output_verbosity(lp_max_verbosity(module_id))`
            // caps the per-connection log verbosity once the module is selected.
            // Each oc-rsync connection runs on its own worker thread whose
            // thread-local `logging::VerbosityConfig` starts at level 0, so seed
            // it here; without that, daemon-side `info_log!`/`debug_log!`
            // emissions stay silent regardless of the client's `-v`, since the
            // daemon's startup `apply_verbosity` only seeded the accept loop.
            // upstream: clientserver.c:1226-1230 runs before
            // limit_output_verbosity(), so a `-v` the module clamps still asks
            // for deletion names.
            let verbose_requested = cfg.flags.verbose_level > 0;
            crate::daemon::apply_verbosity(apply_output_verbosity_limit(
                &mut cfg,
                module.max_verbosity,
            ));
            let levels_request_deletions =
                apply_forwarded_output_words(client_args, module.max_verbosity);
            // upstream: log.c:424-426 - a quiet server drops FINFO before
            // framing it.
            logging::set_quiet(cfg.flags.quiet);

            // Parse long-form arguments that upstream rsync sends via server_options()
            // (options.c:2778-3200). The compact flag string only covers single-char
            // flags; these long-form options must be parsed separately.
            //
            // Rule 12 fail-loud: when a client-only batch flag slips past the
            // client-side sanitiser, surface an explicit `@ERROR` here rather
            // than silently dropping the option and continuing into a wire
            // path that closes mid file-list framing.
            //
            // upstream: an unparseable client arg makes `parse_arguments()` fill
            // `err_buf` (options.c:2051-2054), and `rsync_module()` reports it via
            // `option_error()` and exits `RERR_UNSUPPORTED`
            // (clientserver.c:1254-1267). The `(in daemon mode)` wording used
            // below comes from upstream's `--daemon` command-line parser
            // (options.c:1574-1579), not from this path.
            if let Some(rejection) = apply_long_form_args(client_args, &mut cfg) {
                let (log_text, error_text) = match rejection {
                    ClientArgRejection::Unrecognized(offender) => (
                        format!(
                            "module '{}': refusing client-only flag '{offender}' in daemon mode",
                            ctx.request,
                        ),
                        format!("{offender}: unrecognized option (in daemon mode)"),
                    ),
                    // upstream: options.c:925-936 `option_error()` reports the
                    // parser's own `err_buf` text, so the value's own message
                    // is what reaches the client - not the unknown-option one.
                    ClientArgRejection::InvalidValue(message) => {
                        (format!("module '{}': {message}", ctx.request), message)
                    }
                };
                if let Some(log) = ctx.log_sink {
                    let message = rsync_warning!(log_text).with_role(Role::Daemon);
                    log_message(log, &message);
                }
                // `@RSYNCD: OK` is already on the wire, so the client is
                // reading multiplexed frames; the rejection has to travel as
                // one. upstream: clientserver.c:1235-1277.
                let error = AtError::message(error_text);
                handle_client_arg_rejection_post_handshake(
                    ctx,
                    &error.line(),
                    protocol_version,
                    client_args,
                )?;
                return Ok(None);
            }

            cfg.deletion.suppress_msg_deleted =
                !(verbose_requested || levels_request_deletions || cfg.flags.info_flags.log_format);
            apply_daemon_niceness(client_args);

            // upstream: token.c:55-66 `init_compression_level()` - when -z is in
            // the compact flag string but no explicit --compress-level=N was sent,
            // zlib uses level 6 (the upstream default). Without this, compression_level stays None and the
            // transfer pipeline won't activate token-level compression.
            if cfg.flags.compress && cfg.connection.compression_level.is_none() {
                cfg.connection.compression_level = Some(compress::zlib::CompressionLevel::Default);
            }

            // upstream: main.c:1248-1259 calls `check_alt_basis_dirs()` after
            // `get_local_name(flist, argv[0])` chdir's into the dest directory,
            // so relative basis paths like `--link-dest=../01` resolve against
            // the receiver's destination (a sibling of `dest/00/`), not against
            // the module root. We do not chdir, so resolve relative ref_dirs
            // explicitly against the receiver's dest directory (the positional
            // arg). For sender role positionals are source paths, not a dest;
            // keep the module-root fallback so the legacy compare-dest lookup
            // path stays unchanged.
            //
            // The resolved path is then CLAMPED to the module root rather than
            // dropped: upstream's `sanitize_path()` rewrites a climbing basis
            // (`../sibling` -> `sibling`) and leaves `check_alt_basis_dirs()` to
            // warn that the rewritten path does not exist, so the operator
            // learns their basis was out of tree. Dropping it silently kept the
            // same confinement but withheld the diagnostic
            // (link-dest-module-escape security pin, daemon-link-dest-escape).
            // `module_dir`, not `module.path`: a module entered before its
            // privilege drop is served as `.`, but upstream still sanitizes
            // operator paths against the real `module_dir`
            // (util1.c:1242-1248), and canonicalizing `.` would depend on the
            // working directory.
            // The receiver strips this same root when it matches those paths
            // against the module's filter (main.c:1272 `clean + module_dirlen`).
            let module_root_canonical = served_root.canonical().to_path_buf();
            let resolve_base: std::path::PathBuf = if role == ServerRole::Receiver {
                cfg.args.first().map_or_else(
                    || std::path::PathBuf::from(&module.path),
                    std::path::PathBuf::from,
                )
            } else {
                std::path::PathBuf::from(&module.path)
            };
            cfg.reference_directories.retain_mut(|ref_dir| {
                // upstream prints the SANITIZED value verbatim (main.c:898
                // skips the `curr_dir` join under `sanitize_paths`), which is
                // relative for a relative arg and absolute for an absolute one
                // - `util1.c:1242-1248` re-roots the latter at `module_dir`
                // during the sanitize itself. oc has no chdir, so it keeps the
                // absolute form for the basis lookup and reproduces upstream's
                // spelling only for the diagnostic.
                let arg_was_absolute = ref_dir.path.is_absolute();
                // The receiver asks the module's rules about `requested`, so
                // the path that is opened comes from the same value.
                ref_dir.requested = basis_as_opened(&ref_dir.path);
                let clamped = clamp_basis_to_module(
                    &ref_dir.requested,
                    &resolve_base,
                    &module_root_canonical,
                );

                // SECOND, independent rule: the clamp is lexical, so a name
                // that stays module-relative on paper can still resolve out of
                // the tree through an in-module symlink - the
                // `alt-dest-symlink-race` attack shape, where `mod/cd ->
                // /outside` turns `--link-dest=cd` into a read-disclosure
                // primitive. Upstream refuses that at basis-lookup time in
                // `generator.c:basis_link_stat()` (962-1064); oc drops the basis
                // here instead, before the request reaches the receiver.
                //
                // Deliberately NOT folded into the clamp: `..` is a rewrite
                // upstream never refuses, while a symlink escape is a refusal
                // upstream never rewrites. Collapsing them either re-opens the
                // escape or resurrects the silent-drop the testsuite cell
                // daemon-link-dest-escape exists to detect.
                //
                // ⚠ Opted out of by `insecure links = yes`. upstream:
                // `generator.c:1004` and `:1046` - BOTH confining arms of
                // `basis_link_stat()` carry `&& !symlink_optout_allowed()`, so
                // an opted-out module falls through to the plain `link_stat()`
                // at `generator.c:1064` and FOLLOWS a basis that resolves out
                // of the module tree. The lexical clamp above is
                // `sanitize_path()` and stays unconditional - upstream applies
                // it whatever the opt-out says (`util1.c:1242-1248`); only this
                // symlink-escape refusal is opted out of.
                if !module.insecure_links
                    && basis_resolves_outside_module(&clamped, &module_root_canonical)
                {
                    return false;
                }

                // upstream: main.c:1259 - the server receiver runs
                // `check_alt_basis_dirs()` immediately after that sanitize
                // loop. Warn-only; the exit code is untouched.
                if role == ServerRole::Receiver {
                    let reported = if arg_was_absolute {
                        fast_io::plain_path(&clamped).into_owned()
                    } else {
                        clamped
                            .strip_prefix(&module_root_canonical)
                            .unwrap_or(&clamped)
                            .to_path_buf()
                    };
                    ::core::client::check_alt_basis_dir_at(ref_dir.kind, &clamped, &reported);
                }

                ref_dir.path = clamped;
                true
            });

            // upstream: options.c:2466-2473 - the same `if (sanitize_paths)`
            // block that sanitises the alt-dest dirs also runs `backup_dir`
            // through `sanitize_path(NULL, backup_dir, NULL, 0, SP_DEFAULT)`.
            // An ABSOLUTE --backup-dir therefore re-roots at `module_dir`
            // (util1.c:1242-1248, the `if (!rootdir) rootdir = module_dir`
            // arm), while a RELATIVE one stays relative for the receiver to
            // anchor at its own destination - see `sanitize_backup_dir` for why
            // the relative arm must not go through `clamp_basis_to_module`.
            //
            // Without the absolute arm the daemon resolved `/backup/` against
            // the filesystem root and the backup silently failed. That is not a
            // cosmetic loss: `atomic_create()` makes the backup a PRECONDITION
            // (generator.c:2477-2479 `if (!make_backup(...)) return 0`), so the
            // failure SKIPPED the entry entirely, leaving the destination stale
            // while still exiting 0.
            // These options are quoted in messages, so they stay plain until the
            // receiver opens them.
            let option_root = fast_io::plain_path(&module_root_canonical);
            if let Some(dir) = cfg.backup_dir.as_deref() {
                let sanitized = sanitize_backup_dir(dir, &option_root);
                cfg.backup_dir = Some(sanitized);
            }
            // upstream: main.c:1252-1258 - the server receiver runs the very
            // same `if (sanitize_paths)` block over `partial_dir`
            // (`sanitize_path(NULL, partial_dir, NULL, curr_dir_depth,
            // SP_DEFAULT)`), and clientserver.c:1067-1068 sets `sanitize_paths`
            // whenever the module root is not the chroot root. An ABSOLUTE
            // `--partial-dir` therefore re-roots at `module_dir` (util1.c:1242-1248) instead of naming a
            // filesystem-absolute path, exactly as `--backup-dir` above.
            //
            // Without it an absolute `--partial-dir=/pdir` resolved against the
            // filesystem root, where the daemon has no business writing: the
            // staging `mkstemp` failed EACCES and the entry was reported as an
            // I/O error rather than transferred.
            //
            // A RELATIVE value must NOT go through the basis clamp, though:
            // that clamp folds the destination in and returns an absolute path,
            // which is right only for a consumer that anchors once. This one
            // anchors per file, so the value stays relative - see
            // `sanitize_partial_dir`.
            if let Some(dir) = cfg.partial_dir.as_deref() {
                cfg.partial_dir = Some(sanitize_partial_dir(dir, &resolve_base, &option_root));
            }

            // upstream: clientserver.c:1141-1149 sets `tmpdir` from the
            // module's `temp dir` before parse_arguments() reads the client's
            // argv, so a client --temp-dir replaces it. Either value then goes
            // through the same `sanitize_path(NULL, tmpdir, NULL, 0,
            // SP_DEFAULT)` as --backup-dir (options.c:2415-2416): an absolute
            // value is re-rooted at the module, a relative one stays relative
            // for the receiver to anchor at its destination.
            if cfg.temp_dir.is_none()
                && let Some(ref dir) = module.temp_dir
            {
                cfg.temp_dir = Some(std::path::PathBuf::from(dir));
            }
            if let Some(dir) = cfg.temp_dir.take() {
                cfg.temp_dir = Some(sanitize_backup_dir(&dir, &option_root));
            }
            // upstream: options.c:2696-2697 - a server-local `--files-from`
            // goes through the same `sanitize_path(NULL, files_from, NULL, 0,
            // SP_DEFAULT)` and is then opened relative to the module root the
            // daemon `chdir()`ed into (clientserver.c:1059). `-` is the socket.
            if let Some(path) = cfg.file_selection.files_from_path.as_deref()
                && path != "-"
            {
                let anchored =
                    sanitize_files_from(std::path::Path::new(path), &module_root_canonical);
                cfg.file_selection.files_from_path = Some(anchored.to_string_lossy().into_owned());
            }

            // upstream: daemon-parm.txt:23 - the `dont compress` parameter specifies
            // suffixes that should skip per-file compression during transfer. However,
            // token.c:232-246 set_compression()'s per-file suffix lookup is compiled
            // out under `#if 0` ("No compression algorithms currently allow
            // mid-stream changing of the level."), so a non-`*` suffix list has no
            // per-file wire effect. The only live case is a bare `*`, which
            // collapses the whole zlib stream to store (level 0) at init
            // (token.c:213-218) - still deflated framing, never plain tokens.
            if let Some(dont_compress) = module.dont_compress.as_deref()
                && dont_compress_is_match_all(dont_compress)
            {
                cfg.connection.dont_compress_match_all = true;
            }

            // Only option args count below: everything after the `.` marker is
            // a path.
            let option_args = client_args
                .split(|arg| arg == ".")
                .next()
                .unwrap_or_default();
            // upstream: clientserver.c:763-768 opens the module's `charset =`
            // converter, and :1279-1290 closes it again unless the client sent
            // --iconv. How files are numbered is the first arg pass's choice
            // (options.c:2232-2237) and must match the client's, or contents
            // land under the wrong names.
            //
            // Deviation: 3.5.2 opens the charset at module selection, so one
            // it cannot open ends every session. It is opened here only when
            // the client wants it, because iconv(3) knows charsets that
            // `encoding_rs` does not (cp850) and such a module still serves
            // clients that send no --iconv.
            cfg.connection.unsorted_flist = Some(unsorted_flist);
            if client_requests_iconv(option_args) {
                match resolve_module_charset_converter(module.charset.as_deref()) {
                    Ok(converter) => cfg.connection.iconv = converter,
                    Err(text) => {
                        if let Some(log) = ctx.log_sink {
                            let message = rsync_warning!(text.clone()).with_role(Role::Daemon);
                            log_message(log, &message);
                        }
                        handle_client_arg_rejection_post_handshake(
                            ctx,
                            &text,
                            protocol_version,
                            client_args,
                        )?;
                        return Ok(None);
                    }
                }
            }
            // upstream: clientserver.c:1165-1167 - `-s` in the first arg pass
            // sets protect_args, which compat.c:820 consults.
            cfg.connection.protect_args = has_secluded_args_flag(option_args);

            // upstream: `use_secure_symlinks = am_daemon && (!am_chrooted ||
            // module_dirlen) && !symlink_optout_allowed()` (clientserver.c:1093-1094). Mark the server-side daemon connection so
            // the receiver's DirSandbox open enforces the symlink-refusal
            // policy instead of silently falling back to path-based syscalls -
            // that fall-back is what reopened the chdir-symlink-race attack
            // window once the original CVE-2026-29518 fix landed.
            cfg.connection.is_daemon_connection = true;

            cfg.connection.msgs2stderr =
                daemon_message_route(ctx.reader.get_ref().is_remote_shell(), client_args);

            // upstream: options.c:2598-2604 - the daemon sender paces its own
            // outbound socket writes (io.c:952-953,979-980) at the client's forwarded
            // `--bwlimit` capped by the daemon-wide bwlimit. `ctx.limiter`
            // already holds that daemon-side cap, and it is the SAME limiter that
            // throttles the pre-transfer `@RSYNCD:` text phase
            // (session_runtime.rs `write_limited`); the bulk phase runs on the
            // separate `run_server_with_handshake` writer stack, so carrying the
            // rate here installs one limiter per phase with no double-throttle.
            // A receiver ignores this (main.c:1096), so it is set unconditionally.
            {
                let client_rate = client_args.iter().find_map(|arg| {
                    arg.strip_prefix("--bwlimit=")
                        .and_then(|value| parse_bandwidth_limit(value).ok())
                        .and_then(|components| components.rate())
                });
                let daemon_cap = ctx.limiter.as_ref().map(BandwidthLimiter::limit_bytes);
                // upstream: options.c:2598 `if (daemon_bwlimit && (!bwlimit ||
                // bwlimit > daemon_bwlimit)) bwlimit = daemon_bwlimit;`
                let effective = match (client_rate, daemon_cap) {
                    (Some(client), Some(cap)) => Some(client.min(cap)),
                    (Some(client), None) => Some(client),
                    (None, Some(cap)) => Some(cap),
                    (None, None) => None,
                };
                cfg.connection.bwlimit =
                    effective.map(|rate| BandwidthLimitComponents::new(Some(rate)));
            }

            // upstream: clientserver.c:1201-1206 - `fake super = yes` on the
            // daemon module forces fake-super semantics and caps -XX at -X, so
            // the receiver drops a client's own rsync.%FOO xattrs
            // (xattrs.c:902-906) and only set_stat_xattr() writes %stat. A
            // client's --fake-super on any other module is taken as --super
            // (clientserver.c:1206-1207), recorded as `super_mode` by
            // `apply_long_form_args`, so it never sets fake_super here.
            cfg.fake_super = module.fake_super;
            if module.fake_super {
                cfg.flags.xattrs_level = cfg.flags.xattrs_level.min(1);
            }

            // upstream: clientserver.c:1303-1311 - `daemon_chmod_modes` is armed
            // from the one directive for this session's direction, applied at
            // flist build time (sender) or file finalize time (receiver). A
            // spec that does not parse is logged and the session continues
            // without a daemon chmod.
            match daemon_chmod_for_session(module, chmod_sender) {
                Ok(parsed) if chmod_sender => cfg.daemon_outgoing_chmod = parsed,
                Ok(parsed) => cfg.daemon_incoming_chmod = parsed,
                Err(text) => {
                    if let Some(log) = ctx.log_sink {
                        let message = rsync_warning!(text).with_role(Role::Daemon);
                        log_message(log, &message);
                    }
                }
            }

            // upstream: clientserver.c:1074-1075 - `munge_symlinks = lp_munge_symlinks(module_id)`
            // with `!use_chroot || module_dirlen` as the auto default. The bit is
            // purely daemon-config-driven (no client-side override) and travels
            // through the transfer layer so the sender strips `/rsyncd-munged/`
            // on `readlink()` and the receiver prepends it on `symlink()` writes.
            cfg.munge_symlinks = module.effective_munge_symlinks();
            // upstream: clientserver.c:1071-1072 - `sanitize_paths` is on only
            // while the module path survives the chroot.
            cfg.sanitize_paths = module.sanitize_paths();

            // upstream: clientserver.c:1197-1198 (`ignore errors`) and
            // clientserver.c:1283-1286 (`numeric ids`) - module directives that
            // force transfer behavior for the session once client args are known.
            apply_module_transfer_directives(module, &mut cfg);
            cfg.connection.served_root = Some(served_root.clone());

            Ok(Some(cfg))
        }
        Err(err) => {
            let error = AtError::message(format!("failed to configure server: {err}"));
            send_error(
                ctx.reader.get_mut(),
                ctx.limiter,
                &error,
                SessionExit::Aborted,
                ctx.session_exit_code,
            )?;
            Ok(None)
        }
    }
}
