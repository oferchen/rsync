impl RuntimeOptions {
    /// Returns whether the daemon should fork and detach from the terminal.
    ///
    /// Defaults to `true` on Unix (matching upstream `become_daemon()`) and
    /// `false` on Windows where `fork` is not available.
    pub(crate) fn detach(&self) -> bool {
        self.detach
    }

    /// Returns the configured TCP listen backlog.
    ///
    /// `None` means the listener uses upstream's default of 5.
    ///
    /// upstream: daemon-parm.txt:12 `INTEGER listen_backlog 5`, passed to
    /// `listen()` at socket.c:716.
    pub(crate) fn listen_backlog(&self) -> Option<u32> {
        self.listen_backlog
    }

    /// Returns the configured socket options string.
    ///
    /// upstream: daemon-parm.txt:10 `socket options` STRING. Comma-separated
    /// list of TCP/IP socket options applied to the daemon listener socket
    /// (e.g., `TCP_NODELAY`, `SO_KEEPALIVE`, `SO_SNDBUF=65536`).
    pub(crate) fn socket_options(&self) -> Option<&str> {
        // upstream: socket.c:607-610 - `if (sockopts) set_socket_options(s,
        // sockopts); else set_socket_options(s, lp_socket_options());`
        self.sockopts.as_deref().or(self.socket_options.as_deref())
    }

    /// Returns the configured TCP Fast Open mode.
    ///
    /// Defaults to [`TcpFastOpenMode::Auto`] which enables TFO on platforms
    /// that support it and silently skips elsewhere. `on` requests TFO
    /// unconditionally and surfaces a startup warning when the platform
    /// lacks support.
    pub(crate) const fn tcp_fastopen(&self) -> TcpFastOpenMode {
        self.tcp_fastopen
    }

    /// Returns whether incoming connections require a PROXY protocol header.
    ///
    /// upstream: clientserver.c:1453-1456 `start_daemon()` - checked before any
    /// other client data is read.
    #[allow(dead_code)] // REASON: accessor for daemon listener; wired when async daemon starts
    pub(crate) fn proxy_protocol(&self) -> bool {
        self.proxy_protocol
    }

    /// Returns the directory the daemon chroots into before serving any
    /// connections.
    ///
    /// upstream: daemon-parm.txt:4 `daemon chroot`, applied per connection in
    /// `start_daemon()` (clientserver.c:1470-1495) before the `daemon gid` /
    /// `daemon uid` drop. Deviation from upstream: oc applies it once, before
    /// the accept loop. The accept loop destructures the field directly; this accessor is kept
    /// for callers that hold an opaque `&RuntimeOptions` (e.g. test
    /// inspection of parsed config).
    #[allow(dead_code)] // REASON: accessor for external read-only inspection of parsed runtime options
    pub(crate) fn daemon_chroot(&self) -> Option<&Path> {
        self.daemon_chroot.as_deref()
    }

    /// Returns the CLI verbosity counter (`-v` repeated count).
    ///
    /// Mirrors upstream `verbose` in `options.c`. Each `-v`, stacked short
    /// form (`-vv`, `-vvv`, ...), or `--verbose` increments the counter;
    /// `--no-verbose` / `--no-v` reset it to zero. Consumed by
    /// `apply_verbosity` at startup to seed the thread-local
    /// `logging::VerbosityConfig` so subsequent `info_gte` / `debug_gte`
    /// checks gate log output per upstream's `set_output_verbosity()`
    /// semantics (upstream: options.c:2224).
    pub(crate) fn verbosity(&self) -> u8 {
        self.verbosity
    }
    /// Names the first privilege-drop directive the merged configuration
    /// sets, or `None` when it sets none.
    ///
    /// Covers `daemon uid`/`daemon gid` and every module's `uid`/`gid`,
    /// including a value that failed to resolve. A Windows daemon cannot drop
    /// to a numeric uid/gid, so it refuses any of them at startup.
    #[cfg(any(windows, test))]
    pub(crate) fn configured_privilege_drop_directive(&self) -> Option<String> {
        if self.daemon_uid.is_some()
            || matches!(self.unresolved_daemon_id, Some(UnresolvedId::Uid(_)))
        {
            return Some("'daemon uid'".to_owned());
        }
        if self.daemon_gid.is_some()
            || matches!(self.unresolved_daemon_id, Some(UnresolvedId::Gid(_)))
        {
            return Some("'daemon gid'".to_owned());
        }
        self.modules.iter().find_map(|module| {
            let directive = match (&module.uid, &module.gid, &module.unresolved_id) {
                (Some(_), _, _) | (_, _, Some(UnresolvedId::Uid(_))) => "uid",
                (_, Some(_), _) | (_, _, Some(UnresolvedId::Gid(_))) => "gid",
                _ => return None,
            };
            Some(format!("'{directive}' in module [{}]", module.name))
        })
    }

    /// Applies any configured `--nice` CPU / I/O priority settings.
    pub(crate) fn apply_niceness(&mut self) {
        self.niceness
            .apply_local(core::niceness::ProcessRole::Daemon);
    }
}

#[cfg(test)]
#[allow(dead_code)]
impl RuntimeOptions {
    /// Returns the configured TCP port from the config file `port` directive.
    pub(super) fn rsync_port(&self) -> Option<u16> {
        self.rsync_port
    }

    pub(super) fn modules(&self) -> &[ModuleDefinition] {
        &self.modules
    }

    pub(super) fn bandwidth_limit(&self) -> Option<NonZeroU64> {
        self.bandwidth_limit
    }

    pub(super) fn brand(&self) -> Brand {
        self.brand
    }

    pub(super) fn bandwidth_limit_configured(&self) -> bool {
        self.bandwidth_limit_configured
    }

    pub(super) fn bind_address(&self) -> IpAddr {
        self.bind_address
    }

    pub(super) fn address_family(&self) -> Option<AddressFamily> {
        self.address_family
    }

    /// Returns whether the operator requested a dual-stack listener via
    /// `--ipv4 --ipv6`.
    pub(super) fn dual_stack(&self) -> bool {
        self.dual_stack
    }

    pub(super) fn motd_lines(&self) -> &[String] {
        &self.motd_lines
    }

    pub(super) fn log_file(&self) -> Option<&PathBuf> {
        self.log_file.as_ref()
    }

    /// Daemon-wide `timeout`, bounding the pre-module handshake phase.
    ///
    /// upstream: clientserver.c:1451 reads `lp_timeout(-1)`; `None` is its
    /// `timeout <= 0` arm, which falls back to `DAEMON_HANDSHAKE_TIMEOUT`.
    pub(super) fn daemon_timeout(&self) -> Option<NonZeroU64> {
        self.daemon_timeout
    }

    pub(super) fn pid_file(&self) -> Option<&Path> {
        self.pid_file.as_deref()
    }

    pub(super) fn reverse_lookup(&self) -> bool {
        self.reverse_lookup
    }

    pub(super) fn lock_file(&self) -> Option<&Path> {
        self.lock_file.as_deref()
    }

    pub(super) fn global_secrets_file(&self) -> Option<&Path> {
        self.global_secrets_file.as_deref()
    }

    /// Returns the configured syslog facility, or "daemon" if not set.
    pub(super) fn syslog_facility(&self) -> &str {
        self.syslog_facility.as_deref().unwrap_or("daemon")
    }

    /// Returns the configured syslog tag, or "oc-rsyncd" if not set.
    pub(super) fn syslog_tag(&self) -> &str {
        self.syslog_tag.as_deref().unwrap_or("oc-rsyncd")
    }

    pub(super) fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// Returns the resolved daemon-level uid, if configured.
    pub(super) fn daemon_uid(&self) -> Option<u32> {
        self.daemon_uid
    }

    /// Returns the resolved daemon-level gid, if configured.
    pub(super) fn daemon_gid(&self) -> Option<u32> {
        self.daemon_gid
    }
}
