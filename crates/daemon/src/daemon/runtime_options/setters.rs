impl RuntimeOptions {
    fn set_max_sessions(&mut self, value: NonZeroUsize) -> Result<(), DaemonError> {
        if self.max_sessions.is_some() {
            return Err(duplicate_argument("--max-sessions"));
        }

        self.max_sessions = Some(value);
        Ok(())
    }

    fn set_max_connections(&mut self, value: NonZeroUsize) -> Result<(), DaemonError> {
        if self.max_connections.is_some() {
            return Err(duplicate_argument("--max-connections"));
        }

        self.max_connections = Some(value);
        Ok(())
    }

    fn set_tcp_fastopen(&mut self, mode: TcpFastOpenMode) {
        self.tcp_fastopen = mode;
    }

    fn set_bandwidth_limit(&mut self, limit: Option<NonZeroU64>) -> Result<(), DaemonError> {
        if self.bandwidth_limit_configured {
            return Err(duplicate_argument("--bwlimit"));
        }

        self.bandwidth_limit = limit;
        self.bandwidth_limit_configured = true;
        Ok(())
    }

    /// Records `--log-file`, overriding any value the config file's global
    /// `log file` already supplied.
    ///
    /// upstream: log.c:223-224 - `if (am_daemon && !logfile_name) logfile_name =
    /// lp_log_file(module_id)`. The command-line name is set first and the
    /// config value only fills a still-empty slot, so the CLI wins regardless
    /// of the order `--log-file` and `--config` appear in. A second `--log-file`
    /// is still a duplicate argument; only a config-sourced value yields.
    fn set_log_file(&mut self, path: PathBuf) -> Result<(), DaemonError> {
        if let Some(existing) = &self.log_file {
            if !self.log_file_from_config {
                return Err(duplicate_argument("--log-file"));
            }

            if existing == &path {
                self.log_file_from_config = false;
                return Ok(());
            }
        }

        self.log_file = Some(path);
        self.log_file_from_config = false;
        Ok(())
    }

    fn set_lock_file(&mut self, path: PathBuf) -> Result<(), DaemonError> {
        if let Some(existing) = &self.lock_file {
            if !self.lock_file_from_config {
                return Err(duplicate_argument("--lock-file"));
            }

            if existing == &path {
                self.lock_file_from_config = false;
                return Ok(());
            }
        }

        self.lock_file = Some(path);
        self.lock_file_from_config = false;
        Ok(())
    }

    fn set_pid_file(&mut self, path: PathBuf) -> Result<(), DaemonError> {
        if let Some(existing) = &self.pid_file {
            if !self.pid_file_from_config {
                return Err(duplicate_argument("--pid-file"));
            }

            if existing == &path {
                self.pid_file_from_config = false;
                return Ok(());
            }
        }

        self.pid_file = Some(path);
        self.pid_file_from_config = false;
        Ok(())
    }

    /// Applies a CLI `--address` / `--bind` value. One that does not resolve
    /// is held for the bind step, as rsync 3.5.2 resolves it only there.
    fn set_bind_address_value(&mut self, value: &OsString) -> Result<(), DaemonError> {
        match parse_bind_address(value) {
            Ok(addr) => self.set_bind_address(addr),
            Err(failure) => {
                self.bind_address_failure = Some(failure);
                self.bind_address_overridden = true;
                Ok(())
            }
        }
    }

    fn set_bind_address(&mut self, addr: IpAddr) -> Result<(), DaemonError> {
        if let Some(family) = self.address_family {
            if !family.matches(addr) {
                return Err(match family {
                    AddressFamily::Ipv4 => config_error(
                        "cannot bind an IPv6 address when --ipv4 is specified".to_owned(),
                    ),
                    AddressFamily::Ipv6 => config_error(
                        "cannot bind an IPv4 address when --ipv6 is specified".to_owned(),
                    ),
                });
            }
        } else {
            self.address_family = Some(AddressFamily::from_ip(addr));
        }

        self.bind_address = addr;
        self.bind_address_failure = None;
        self.bind_address_overridden = true;
        Ok(())
    }

    fn force_address_family(&mut self, family: AddressFamily) -> Result<(), DaemonError> {
        if let Some(existing) = self.address_family {
            if existing != family {
                // `--ipv4 --ipv6` together (or `--ipv6 --ipv4`) requests a
                // dual-stack listener: bind one socket per family and fail
                // only when both bind attempts fail. This mirrors upstream
                // rsync's `default_af_hint = 0` ("any protocol") which lets
                // getaddrinfo return both families and `open_socket_in`
                // iterates them. The bind-address conflict still errors
                // because an explicit IPv4/IPv6 address can only match one
                // family.
                if self.bind_address_overridden {
                    let text = match existing {
                        AddressFamily::Ipv4 => {
                            "cannot use --ipv6 with an IPv4 bind address".to_owned()
                        }
                        AddressFamily::Ipv6 => {
                            "cannot use --ipv4 with an IPv6 bind address".to_owned()
                        }
                    };
                    return Err(config_error(text));
                }
                self.dual_stack = true;
                return Ok(());
            }
        } else {
            self.address_family = Some(family);
        }

        match family {
            AddressFamily::Ipv4 => {
                if matches!(self.bind_address, IpAddr::V6(_)) {
                    if self.bind_address_overridden {
                        return Err(config_error(
                            "cannot use --ipv4 with an IPv6 bind address".to_owned(),
                        ));
                    }
                    self.bind_address = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
                } else if !self.bind_address_overridden {
                    self.bind_address = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
                }
            }
            AddressFamily::Ipv6 => {
                if matches!(self.bind_address, IpAddr::V4(_)) {
                    if self.bind_address_overridden {
                        return Err(config_error(
                            "cannot use --ipv6 with an IPv4 bind address".to_owned(),
                        ));
                    }
                    self.bind_address = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
                } else if !self.bind_address_overridden {
                    self.bind_address = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
                }
            }
        }

        Ok(())
    }

    fn set_cli_secrets_file(&mut self, path: PathBuf) -> Result<(), DaemonError> {
        if self.global_secrets_from_cli {
            return Err(duplicate_argument("--secrets-file"));
        }

        let path = Some(path);
        path.clone_into(&mut self.global_secrets_file);
        self.global_secrets_from_config = false;
        self.global_secrets_from_cli = true;

        if let Some(global) = path {
            for module in &mut self.modules {
                if module.secrets_file.is_none() {
                    module.secrets_file = Some(global.clone());
                }
            }
        }

        Ok(())
    }

    /// Loads the `--motd-file` / `--motd` greeting.
    ///
    /// upstream: clientserver.c:192 reads `motd file` through
    /// `open_no_attacker_symlinks()`; these oc-only flags name the same file
    /// and are read by the same, typically root, daemon, so they take the
    /// same ownership walk as the config directive.
    fn load_motd_file(&mut self, value: &OsString) -> Result<(), DaemonError> {
        let path = PathBuf::from(value.clone());
        let contents = crate::daemon::operator_file::read_to_string(&path)
            .map_err(|error| motd_io_error(&path, error))?;

        for raw_line in contents.lines() {
            let mut line = String::new();
            raw_line.trim_end_matches('\r').clone_into(&mut line);
            self.motd_lines.push(line);
        }

        Ok(())
    }

    fn push_motd_line(&mut self, value: OsString) {
        let mut line = String::new();
        value
            .to_string_lossy()
            .trim_matches(['\r', '\n'])
            .clone_into(&mut line);
        self.motd_lines.push(line);
    }
}
