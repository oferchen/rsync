impl RuntimeOptions {
    fn load_config_modules(
        &mut self,
        value: &OsString,
        seen_modules: &mut HashSet<String>,
    ) -> Result<(), DaemonError> {
        let path = PathBuf::from(value.clone());
        let parsed = parse_config_modules_with_dparams(&path, &self.dparams)?;
        // upstream: clientserver.c:1826 - the listening daemon reads its own
        // settings (pid file, port, address, listener socket options and
        // backlog, the QUIC listener) from a globals-only load that stops at
        // the first module header; each connection then re-reads the whole
        // file (clientserver.c:1434 load_config(0)) for everything else.
        let startup = parse_config_globals_only(&path, &self.dparams)?;

        // Retain the config path for SIGHUP reload. Only the first config
        // file loaded is reloadable; subsequent --config flags add modules
        // but the first path is the one re-read on SIGHUP. Deviation from
        // upstream: upstream has no SIGHUP reload and instead re-reads its one
        // config file on every connection (clientserver.c:1434).
        if self.config_path.is_none() {
            self.config_path = Some(path);
        }

        for (options, origin) in parsed.global_refuse_options {
            self.inherit_global_refuse_options(options, &origin)?;
        }

        if let Some((pid_file, origin)) = startup.pid_file {
            self.set_config_pid_file(pid_file, &origin)?;
        }

        if let Some((reverse_lookup, origin)) = parsed.reverse_lookup {
            self.set_reverse_lookup_from_config(reverse_lookup, &origin)?;
        }

        if let Some((lock_file, origin)) = parsed.lock_file {
            self.set_config_lock_file(lock_file, &origin)?;
        }

        // upstream: clientserver.c:1854 - `daemon_main` calls `log_init(0)`
        // before accepting anything, and `log_init` resolves the name through
        // `lp_log_file(module_id)` at `module_id < 0`, i.e. the global value.
        // Without this the daemon-wide log is never opened and the startup
        // banner plus every pre-module diagnostic goes nowhere.
        if let Some((log_file, origin)) = parsed.log_file {
            self.set_config_log_file(log_file, &origin)?;
        }

        // upstream: clientserver.c:1451 - the handshake bound is armed from
        // `lp_timeout(-1)`, so the daemon-wide value must survive parsing as a
        // global and not only as the module default it also seeds. Last-wins,
        // matching `lp_load()`: a later declaration replaces an earlier one.
        if let Some((timeout, _origin)) = parsed.daemon_timeout {
            self.daemon_timeout = timeout;
        }

        // QUIC listener identity (oc extension). Directive parsing already
        // resolved the paths config-relative and rejected any module-scoped use;
        // a later occurrence overwrites an earlier one, matching the last-wins
        // policy of the other global path directives. Both-or-neither is
        // enforced once, after all config sources are merged, in parse_with_brand.
        #[cfg(feature = "quic")]
        if let Some((cert, _origin)) = startup.quic_cert_file {
            self.quic_cert_file = Some(cert);
        }
        #[cfg(feature = "quic")]
        if let Some((key, _origin)) = startup.quic_key_file {
            self.quic_key_file = Some(key);
        }
        // QUIC client-auth CA (oc extension). When set, the QUIC listener
        // requires and verifies a client certificate against this bundle (mutual
        // TLS); unset, no client certificate is requested. Last-wins, like the
        // other global path directives; module-scoped use was already rejected.
        #[cfg(feature = "quic")]
        if let Some((client_ca, _origin)) = startup.quic_client_ca_file {
            self.quic_client_ca_file = Some(client_ca);
        }
        // QUIC listener port (oc extension). Unset means the QUIC listener
        // shares the daemon TCP `port`; a value here overrides that
        // independently. Directive parsing already coerced a `quic port = 0`
        // to the well-known rsync port 873, mirroring the TCP `port = 0` path.
        #[cfg(feature = "quic")]
        if let Some((port, _origin)) = startup.quic_port {
            self.quic_port = Some(port);
        }
        // QUIC Retry policy (oc extension). Unset keeps Retry under load.
        #[cfg(feature = "quic")]
        if let Some((retry, _origin)) = startup.quic_retry {
            self.quic_retry = Some(retry);
        }
        // QUIC listener addresses (oc extension). Unset follows the TCP
        // listener's addresses.
        #[cfg(feature = "quic")]
        if let Some((addresses, _origin)) = startup.quic_address {
            self.quic_address = Some(addresses);
        }

        if let Some((secrets, origin)) = parsed.global_secrets_file {
            self.set_global_secrets_file(secrets, &origin)?;
        }

        if let Some((incoming, origin)) = parsed.global_incoming_chmod {
            self.set_global_incoming_chmod(incoming, &origin)?;
        }

        if let Some((outgoing, origin)) = parsed.global_outgoing_chmod {
            self.set_global_outgoing_chmod(outgoing, &origin)?;
        }

        if let Some((facility, origin)) = parsed.syslog_facility {
            self.set_syslog_facility_from_config(facility, &origin)?;
        }

        if let Some((tag, origin)) = parsed.syslog_tag {
            self.set_syslog_tag_from_config(tag, &origin)?;
        }

        // Apply the `address` directive only when no CLI --address/--bind was given.
        // upstream: clientserver.c:1851-1852 `daemon_main()` - CLI --address
        // overrides the config file `address`.
        if let Some((resolved, _origin)) = startup.bind_address
            && !self.bind_address_overridden
        {
            match resolved {
                Ok(addr) => {
                    self.bind_address = addr;
                    self.address_family = Some(AddressFamily::from_ip(addr));
                }
                Err(failure) => self.bind_address_failure = Some(failure),
            }
            self.bind_address_overridden = true;
        }

        if let Some((uid_str, origin)) = parsed.daemon_uid {
            self.set_daemon_uid_from_config(&uid_str, &origin)?;
        }

        if let Some((gid_str, origin)) = parsed.daemon_gid {
            self.set_daemon_gid_from_config(&gid_str, &origin)?;
        }

        if let Some((backlog, origin)) = startup.listen_backlog {
            self.set_listen_backlog_from_config(backlog, &origin)?;
        }

        // upstream: clientserver.c:1849-1850 `daemon_main()` - config `port`
        // overrides the default listening port unless CLI `--port` was given.
        if let Some((port, _origin)) = startup.rsync_port {
            self.rsync_port = Some(port);
            if !self.port_overridden {
                self.port = port;
            }
        }

        if let Some((opts, origin)) = startup.socket_options {
            self.set_socket_options_from_config(opts, &origin)?;
        }

        if let Some((enabled, _origin)) = parsed.proxy_protocol {
            self.proxy_protocol = enabled;
        }

        if let Some((patterns, _origin)) = parsed.proxy_protocol_hosts {
            self.proxy_protocol_hosts = patterns;
        }

        if let Some((chroot_path, _origin)) = parsed.daemon_chroot {
            self.daemon_chroot = Some(chroot_path);
        }

        if !parsed.motd_lines.is_empty() {
            self.motd_lines.extend(parsed.motd_lines);
        }

        let mut modules = parsed.modules;
        if let Some(global) = &self.global_refuse_options {
            for module in &mut modules {
                module.inherit_refuse_options(global);
            }
        }

        if let Some(incoming) = self.global_incoming_chmod.as_deref() {
            for module in &mut modules {
                module.inherit_incoming_chmod(Some(incoming));
            }
        }

        if let Some(outgoing) = self.global_outgoing_chmod.as_deref() {
            for module in &mut modules {
                module.inherit_outgoing_chmod(Some(outgoing));
            }
        }

        for module in modules {
            if !seen_modules.insert(module.name.clone()) {
                return Err(duplicate_module(&module.name));
            }
            self.modules.push(module);
        }

        Ok(())
    }

    fn inherit_global_refuse_options(
        &mut self,
        options: Vec<String>,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.global_refuse_options {
            if existing != &options {
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'refuse options' directive in global section",
                ));
            }
            return Ok(());
        }

        for module in &mut self.modules {
            module.inherit_refuse_options(&options);
        }

        self.global_refuse_options = Some(options);
        Ok(())
    }

    fn set_global_incoming_chmod(
        &mut self,
        value: String,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.global_incoming_chmod {
            if existing != &value {
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'incoming chmod' directive in global section",
                ));
            }
            return Ok(());
        }

        for module in &mut self.modules {
            module.inherit_incoming_chmod(Some(&value));
        }

        self.global_incoming_chmod = Some(value);
        Ok(())
    }

    fn set_global_outgoing_chmod(
        &mut self,
        value: String,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.global_outgoing_chmod {
            if existing != &value {
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'outgoing chmod' directive in global section",
                ));
            }
            return Ok(());
        }

        for module in &mut self.modules {
            module.inherit_outgoing_chmod(Some(&value));
        }

        self.global_outgoing_chmod = Some(value);
        Ok(())
    }

    fn set_syslog_facility_from_config(
        &mut self,
        value: String,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.syslog_facility {
            if self.syslog_facility_from_config {
                if existing == &value {
                    return Ok(());
                }
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'syslog facility' directive in global section",
                ));
            }
            return Ok(());
        }

        self.syslog_facility = Some(value);
        self.syslog_facility_from_config = true;
        Ok(())
    }

    fn set_syslog_tag_from_config(
        &mut self,
        value: String,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.syslog_tag {
            if self.syslog_tag_from_config {
                if existing == &value {
                    return Ok(());
                }
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'syslog tag' directive in global section",
                ));
            }
            return Ok(());
        }

        self.syslog_tag = Some(value);
        self.syslog_tag_from_config = true;
        Ok(())
    }

    fn set_listen_backlog_from_config(
        &mut self,
        value: u32,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = self.listen_backlog {
            if self.listen_backlog_from_config {
                if existing == value {
                    return Ok(());
                }
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'listen backlog' directive in global section",
                ));
            }
            return Ok(());
        }

        self.listen_backlog = Some(value);
        self.listen_backlog_from_config = true;
        Ok(())
    }

    fn set_socket_options_from_config(
        &mut self,
        value: String,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.socket_options {
            if self.socket_options_from_config {
                if *existing == value {
                    return Ok(());
                }
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'socket options' directive in global section",
                ));
            }
            return Ok(());
        }

        self.socket_options = Some(value);
        self.socket_options_from_config = true;
        Ok(())
    }

    fn set_config_pid_file(
        &mut self,
        path: PathBuf,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.pid_file {
            if self.pid_file_from_config {
                if existing == &path {
                    return Ok(());
                }
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'pid file' directive in global section",
                ));
            }

            return Ok(());
        }

        self.pid_file = Some(path);
        self.pid_file_from_config = true;
        Ok(())
    }

    fn set_reverse_lookup_from_config(
        &mut self,
        value: bool,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if self.reverse_lookup_configured {
            return Err(config_parse_error(
                &origin.path,
                origin.line,
                "duplicate 'reverse lookup' directive in global section",
            ));
        }

        self.reverse_lookup = value;
        self.reverse_lookup_configured = true;
        Ok(())
    }

    fn set_config_lock_file(
        &mut self,
        path: PathBuf,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.lock_file {
            if self.lock_file_from_config {
                if existing == &path {
                    return Ok(());
                }
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'lock file' directive in global section",
                ));
            }

            return Ok(());
        }

        self.lock_file = Some(path);
        self.lock_file_from_config = true;
        Ok(())
    }

    /// Adopts the config file's global `log file` as the daemon-wide log,
    /// unless `--log-file` already named one.
    ///
    /// Mirrors `set_config_lock_file`: a repeated global directive is a config
    /// error unless it repeats the same path, and a CLI-sourced value is left
    /// untouched so `--log-file` keeps precedence (log.c:216-217).
    fn set_config_log_file(
        &mut self,
        path: PathBuf,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.log_file {
            if self.log_file_from_config {
                if existing == &path {
                    return Ok(());
                }
                return Err(config_parse_error(
                    &origin.path,
                    origin.line,
                    "duplicate 'log file' directive in global section",
                ));
            }

            return Ok(());
        }

        self.log_file = Some(path);
        self.log_file_from_config = true;
        Ok(())
    }

    fn set_global_secrets_file(
        &mut self,
        path: PathBuf,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if let Some(existing) = &self.global_secrets_file
            && self.global_secrets_from_config
        {
            if existing == &path {
                return Ok(());
            }

            return Err(config_parse_error(
                &origin.path,
                origin.line,
                "duplicate 'secrets file' directive in global section",
            ));
        }

        self.global_secrets_file = Some(path);
        self.global_secrets_from_config = true;
        Ok(())
    }

    /// Resolves a uid string (username or numeric) and stores it as the daemon uid.
    ///
    /// upstream: daemon-parm.txt:6 `daemon uid` accepts both numeric IDs and
    /// usernames, resolved per connection by `start_daemon()`
    /// (clientserver.c:1522). Deviation from upstream: resolution happens at
    /// config load time. A name that does not resolve is kept for the
    /// per-connection refusal. The gid is applied after the uid and replaces
    /// it, so an unresolved gid's refusal wins as in clientserver.c:1506-1532.
    fn set_daemon_uid_from_config(
        &mut self,
        value: &str,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if self.daemon_uid.is_some()
            || matches!(self.unresolved_daemon_id, Some(UnresolvedId::Uid(_)))
        {
            return Err(config_parse_error(
                &origin.path,
                origin.line,
                "duplicate 'uid' directive in global section",
            ));
        }

        match resolve_uid(value) {
            Ok(resolved) => self.daemon_uid = Some(resolved),
            Err(_) => self.unresolved_daemon_id = Some(UnresolvedId::Uid(value.to_owned())),
        }
        Ok(())
    }

    /// Resolves a gid string (groupname or numeric) and stores it as the daemon gid.
    ///
    /// upstream: daemon-parm.txt:5 `daemon gid` accepts both numeric IDs and
    /// group names, resolved per connection by `start_daemon()`
    /// (clientserver.c:1509). Deviation from upstream: resolution happens at
    /// config load time. A name that does not resolve is kept for the
    /// per-connection refusal, replacing an unresolved uid.
    fn set_daemon_gid_from_config(
        &mut self,
        value: &str,
        origin: &ConfigDirectiveOrigin,
    ) -> Result<(), DaemonError> {
        if self.daemon_gid.is_some()
            || matches!(self.unresolved_daemon_id, Some(UnresolvedId::Gid(_)))
        {
            return Err(config_parse_error(
                &origin.path,
                origin.line,
                "duplicate 'gid' directive in global section",
            ));
        }

        match resolve_gid(value) {
            Ok(resolved) => self.daemon_gid = Some(resolved),
            Err(_) => self.unresolved_daemon_id = Some(UnresolvedId::Gid(value.to_owned())),
        }
        Ok(())
    }
}
