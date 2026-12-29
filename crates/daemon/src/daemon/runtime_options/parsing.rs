impl RuntimeOptions {
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn parse(arguments: &[OsString]) -> Result<Self, DaemonError> {
        Self::parse_with_brand(arguments, Brand::Oc, true)
    }

    /// Reports whether this parser recognises the option spelling `option`.
    ///
    /// The answer comes from the parser itself rather than a second list, so it
    /// cannot drift from the chain below. A value-taking option named without
    /// its value still fails, but with a missing-argument error; only
    /// `unknown option` means the spelling is unknown. Host configuration is
    /// excluded so the answer depends on the parser alone.
    #[cfg(test)]
    pub(crate) fn option_is_recognised(option: &str) -> bool {
        let arguments = [OsString::from(option)];
        match Self::parse_with_brand(&arguments, Brand::Oc, false) {
            Ok(_) => true,
            Err(error) => !error.to_string().contains("unknown option"),
        }
    }

    fn parse_with_brand(
        arguments: &[OsString],
        brand: Brand,
        load_defaults: bool,
    ) -> Result<Self, DaemonError> {
        Self::parse_arguments(arguments, brand, load_defaults, true)
    }

    /// Checks `arguments` alone, reading no `rsyncd.conf`, so an inetd daemon
    /// can report a bad option before it redirects stderr.
    ///
    /// upstream: main.c:2128 parse_arguments() runs before main.c:2171
    /// daemon_main() redirects stderr and reads the config
    /// (clientserver.c:1899-1910).
    pub(crate) fn check_arguments(arguments: &[OsString], brand: Brand) -> Result<(), DaemonError> {
        Self::parse_arguments(arguments, brand, false, false).map(drop)
    }

    fn parse_arguments(
        arguments: &[OsString],
        brand: Brand,
        load_defaults: bool,
        read_config: bool,
    ) -> Result<Self, DaemonError> {
        let mut options = Self {
            brand,
            dparams: collect_dparams(arguments, brand)?,
            ..Default::default()
        };
        let mut seen_modules = HashSet::new();
        if load_defaults && !config_argument_present(arguments) {
            if let Some(path) = environment_config_override() {
                options.load_config_modules(&path, &mut seen_modules)?;
            } else if let Some(path) = default_config_path_if_present(brand) {
                options.load_config_modules(&path, &mut seen_modules)?;
            }
        }

        if load_defaults && options.global_secrets_file.is_none() {
            if let Some((path, env)) = environment_secrets_override() {
                let path_buf = PathBuf::from(&path);
                if let Some(validated) = validate_secrets_file_from_env(&path_buf, env)? {
                    options.global_secrets_file = Some(validated);
                    options.global_secrets_from_config = false;
                }
            } else if let Some(path) = default_secrets_path_if_present(brand) {
                options.global_secrets_file = Some(PathBuf::from(&path));
                options.global_secrets_from_config = false;
            }
        }

        let mut iter = arguments.iter();
        let mut inline_modules: Vec<(usize, &OsString)> = Vec::new();
        let mut zero_copy_flag = None;

        while let Some(argument) = iter.next() {
            if take_option_value(argument, &mut iter, "--dparam")?.is_some() {
                // Collected by `collect_dparams` before any config was read.
            } else if argument == "-M" {
                iter.next();
            } else if argument.as_encoded_bytes().starts_with(b"-M") {
                // `-Mname=value`, also collected by `collect_dparams`.
            } else if let Some(value) = take_option_value(argument, &mut iter, "--sockopts")? {
                options.sockopts = Some(value.to_string_lossy().into_owned());
            } else if let Some(value) = take_option_value(argument, &mut iter, "--port")? {
                options.port = read_option_number(argument, &value, brand, parse_popt_port)?;
                // upstream: clientserver.c:1935 - `--port 0` is treated as
                // "unspecified": it does not override a config `port` directive
                // and falls through to the 873 default below. Only a non-zero
                // CLI port suppresses the config value.
                options.port_overridden = options.port != 0;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--bind")? {
                options.set_bind_address_value(&value)?;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--address")? {
                options.set_bind_address_value(&value)?;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--config")? {
                if read_config {
                    options.load_config_modules(&value, &mut seen_modules)?;
                }
            } else if let Some(value) = take_option_value(argument, &mut iter, "--motd-file")? {
                options.load_motd_file(&value)?;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--motd")? {
                options.load_motd_file(&value)?;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--motd-line")? {
                options.push_motd_line(value);
            } else if let Some(value) = take_option_value(argument, &mut iter, "--bwlimit")? {
                // upstream: options.c long_daemon_options[] - popt stores the
                // number each time, so the last one counts.
                options.bandwidth_limit =
                    read_option_number(argument, &value, brand, parse_runtime_bwlimit)?;
            } else if argument == "--no-bwlimit" {
                options.bandwidth_limit = None;
            } else if argument == "--once" {
                options.set_max_sessions(NonZeroUsize::new(1).expect("1 is nonzero"))?;
            } else if argument == "--zero-copy" {
                zero_copy_flag = Some(fast_io::ZeroCopyPolicy::Enabled);
            } else if argument == "--no-zero-copy" {
                zero_copy_flag = Some(fast_io::ZeroCopyPolicy::Disabled);
            } else if let Some(value) = take_option_value(argument, &mut iter, "--nice")? {
                let spec = value.to_string_lossy();
                if options.niceness.parse_into(&spec).is_err() {
                    return Err(config_error(format!(
                        "Invalid argument passed to --nice ({spec})"
                    )));
                }
            } else if argument == "--no-nice" {
                options.niceness.reset();
            } else if argument == "--no-detach" {
                options.detach = false;
            } else if argument == "--detach" {
                options.detach = true;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--max-sessions")? {
                let max = parse_max_sessions(&value)?;
                options.set_max_sessions(max)?;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--max-connections")?
            {
                let max = parse_max_connections(&value)?;
                options.set_max_connections(max)?;
            } else if argument == "--ipv4" || argument == "-4" {
                // upstream: options.c:934-935 `long_daemon_options` maps both
                // `--ipv4`/`-4` and `--ipv6`/`-6` onto `default_af_hint`.
                options.force_address_family(AddressFamily::Ipv4)?;
            } else if argument == "--ipv6" || argument == "-6" {
                options.force_address_family(AddressFamily::Ipv6)?;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--tcp-fastopen")? {
                options.set_tcp_fastopen(parse_tcp_fastopen_mode(&value, brand)?);
            } else if let Some(value) = take_option_value(argument, &mut iter, "--log-file-format")?
            {
                // upstream: options.c:939 - a repeated option simply
                // overwrites `logfile_format`, so the last value wins.
                options.log_file_format = Some(value.to_string_lossy().into_owned());
            } else if let Some(value) = take_option_value(argument, &mut iter, "--log-file")? {
                options.set_log_file(PathBuf::from(value));
            } else if let Some(value) = take_option_value(argument, &mut iter, "--lock-file")? {
                options.set_lock_file(PathBuf::from(value))?;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--secrets-file")? {
                let validated = validate_cli_secrets_file(PathBuf::from(value))?;
                options.set_cli_secrets_file(validated)?;
            } else if let Some(value) = take_option_value(argument, &mut iter, "--pid-file")? {
                options.set_pid_file(PathBuf::from(value))?;
            } else if argument == "--verbose" {
                options.verbosity = options.verbosity.saturating_add(1);
            } else if argument == "--no-verbose" || argument == "--no-v" {
                options.verbosity = 0;
            } else if is_stacked_short_verbose(argument) {
                let extra = argument.to_string_lossy().matches('v').count();
                options.verbosity = options.verbosity.saturating_add(extra as u8);
            } else if argument == "--module" {
                let value = iter
                    .next()
                    .ok_or_else(|| missing_argument_value("--module"))?;
                inline_modules.push((options.modules.len() + inline_modules.len(), value));
            } else {
                return Err(refused_daemon_option(argument, "unknown option", brand));
            }
        }

        // A `--module` starts from the global section's values, as a config
        // section does, wherever the config stands on the command line.
        for (position, value) in inline_modules {
            let module = parse_module_definition(
                value,
                options.global_secrets_file.as_deref(),
                options.global_incoming_chmod.as_deref(),
                options.global_outgoing_chmod.as_deref(),
                options.global_refuse_options.as_deref(),
            )?;
            if !seen_modules.insert(module.name.clone()) {
                return Err(duplicate_module(&module.name));
            }
            options.modules.insert(position, module);
        }

        if let Some(format) = &options.log_file_format {
            for module in &mut options.modules {
                module.apply_log_file_format(format);
            }
        }

        options.zero_copy_policy = fast_io::server_zero_copy_policy(zero_copy_flag);
        for module in &mut options.modules {
            module.zero_copy_policy = options.zero_copy_policy;
        }

        // upstream: clientserver.c:1935-1936 `daemon_main()` -
        //   `if (rsync_port == 0 && (rsync_port = lp_rsync_port()) == 0)
        //        rsync_port = RSYNC_PORT;`
        // After CLI and config resolution, a still-zero port coerces to the
        // well-known rsync port 873 rather than binding a kernel-assigned
        // ephemeral port. Applied once here so both the sync and async daemon
        // bind paths share the same 0 -> 873 coercion.
        if options.port == 0 {
            options.port = DEFAULT_PORT;
        }

        // upstream: daemon-parm.txt:34 pairs `lock_file` with DEFAULT_LOCK_FILE,
        // which rsync.h:33 defines as "/var/run/rsyncd.lock", so a daemon whose
        // configuration names no `lock file` still coordinates `max connections`
        // slots through that path (connection.c:26-49 claim_connection).
        // Sessions run in a process per connection on Unix and Windows alike,
        // so the lock file is the only cross-process slot ledger.
        if options.lock_file.is_none() {
            options.lock_file = Some(PathBuf::from(DEFAULT_LOCK_FILE));
        }

        // The QUIC daemon listener runs in a forked front process, so it exists
        // only on Unix. A Windows daemon refuses any QUIC directive instead of
        // starting without the listener the operator asked for.
        #[cfg(all(windows, feature = "quic"))]
        if let Some(directive) = options.configured_quic_directive() {
            return Err(config_error(format!(
                "'{directive}' is set, but the QUIC daemon is not supported on Windows"
            )));
        }

        // Windows has no setuid/setgid, only account-name impersonation, so a
        // numeric uid/gid drop cannot be honoured. Refuse to start rather than
        // serve with the privileges the operator asked to drop. Upstream has no
        // Windows build: rsync_module() (clientserver.c:1136-1171) and
        // start_daemon() (clientserver.c:1593-1617) always perform the drop.
        #[cfg(windows)]
        if let Some(directive) = options.configured_privilege_drop_directive() {
            return Err(config_error(format!(
                "{directive} is set, but a Windows daemon cannot drop privileges to a uid or gid"
            )));
        }

        // QUIC listener identity is a certificate/key pair: the listener needs
        // both to present an identity, and upstream rsync-ssl keeps
        // RSYNC_SSL_CERT / RSYNC_SSL_KEY distinct (docs/design/quic-transport-
        // policy.md, decision A). Enforce both-or-neither once, after CLI, env,
        // and every config file have merged, so a key split across sources still
        // validates. Fail loudly rather than silently binding an unexpected
        // self-signed identity when only half the pair is named.
        #[cfg(feature = "quic")]
        match (
            options.quic_cert_file.is_some(),
            options.quic_key_file.is_some(),
        ) {
            (true, false) => {
                return Err(config_error(
                    "'quic cert file' requires 'quic key file' to be set as well".to_owned(),
                ));
            }
            (false, true) => {
                return Err(config_error(
                    "'quic key file' requires 'quic cert file' to be set as well".to_owned(),
                ));
            }
            _ => {}
        }

        Ok(options)
    }
}

/// Returns `true` when `arg` is `-v`, `-vv`, `-vvv`, ... (a hyphen followed
/// by one or more `v` characters and nothing else).
///
/// upstream: options.c:1820-1822 - popt delivers each stacked `v` as its own
/// `'v'` option, so `-vvv` increments `verbose` by three. The daemon accepts the same stacked form via popt's short-option
/// dispatch.
fn is_stacked_short_verbose(arg: &OsString) -> bool {
    let bytes = arg.as_encoded_bytes();
    bytes.len() >= 2 && bytes[0] == b'-' && bytes[1..].iter().all(|&b| b == b'v')
}

/// Collects the `--dparam`/`-M` overrides from the daemon's arguments.
///
/// upstream: options.c:1808-1818 - each value must contain `=`, otherwise
/// "--dparam value is missing an '='" ends the parse (`RERR_SYNTAX`); after
/// the whole command line is read, options.c:1842 set_dparams(1) refuses a
/// name that is not a daemon parameter with `Unknown parameter "<name>"`. The
/// overrides are collected before any config file is read because
/// `--config` loads its file as it is parsed here, and upstream applies the
/// overrides to every config it reads.
fn collect_dparams(arguments: &[OsString], brand: Brand) -> Result<Vec<String>, DaemonError> {
    let mut dparams = Vec::new();
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        let value = if let Some(value) = take_option_value(argument, &mut iter, "--dparam")? {
            value
        } else if argument == "-M" {
            iter.next()
                .cloned()
                .ok_or_else(|| missing_argument_value("-M"))?
        } else if let Some(rest) = argument.as_encoded_bytes().strip_prefix(b"-M") {
            OsString::from(String::from_utf8_lossy(rest).into_owned())
        } else {
            continue;
        };
        let value = value.to_string_lossy().into_owned();
        if !value.contains('=') {
            return Err(dparam_missing_equals(&value, brand));
        }
        dparams.push(value);
    }
    if let Some(unknown) = dparams
        .iter()
        .map(|dparam| {
            dparam
                .split_once('=')
                .map_or(dparam.as_str(), |(name, _)| name)
        })
        .find(|name| !is_daemon_parameter(name))
    {
        return Err(daemon_syntax_error(format!(
            "Unknown parameter \"{unknown}\""
        )));
    }
    Ok(dparams)
}
