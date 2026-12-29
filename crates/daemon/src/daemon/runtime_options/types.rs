/// Daemon settings merged from the command line and the config file's globals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RuntimeOptions {
    brand: Brand,
    bind_address: IpAddr,
    port: u16,
    max_sessions: Option<NonZeroUsize>,
    /// Maximum number of concurrently active client connections.
    ///
    /// When set, the accept loop consults [`ConnectionCounter::active`] before
    /// spawning a worker thread. If the cap is reached, the new socket is
    /// refused with `@ERROR: max connections (N) reached -- try again later`
    /// and closed without dispatching a session, while the accept loop keeps
    /// running. Distinct from `max_sessions`, which caps total served sessions.
    ///
    /// Deviation from upstream: upstream has no daemon-wide cap; its only
    /// limit is the per-module `max connections` that `rsync_module()` enforces
    /// via `claim_connection()` (clientserver.c:831-840), whose error text this
    /// reuses.
    max_connections: Option<NonZeroUsize>,
    pub(crate) modules: Vec<ModuleDefinition>,
    motd_lines: Vec<String>,
    bandwidth_limit: Option<NonZeroU64>,
    address_family: Option<AddressFamily>,
    /// Whether `address_family` is only that of the bind address, not one asked
    /// for with `--ipv4` or `--ipv6`.
    family_from_address: bool,
    /// Set when both `--ipv4` and `--ipv6` are requested on the CLI.
    ///
    /// Mirrors upstream rsync's `default_af_hint = 0` ("any protocol") when
    /// the operator wants the daemon to bind one listener per family rather
    /// than picking one. The accept-loop interprets this as "iterate IPv6
    /// then IPv4, surface per-family bind failures as warnings, succeed as
    /// long as at least one family bound." See
    /// `target/interop/upstream-src/rsync-3.5.3/socket.c:561-659`
    /// (`open_socket_in`) for the family-iteration loop oc-rsync reproduces.
    pub(crate) dual_stack: bool,
    bind_address_overridden: bool,
    /// An `address` / `--address` that did not resolve, reported at bind.
    bind_address_failure: Option<BindAddressFailure>,
    port_overridden: bool,
    log_file: Option<PathBuf>,
    log_file_from_config: bool,
    /// `--log-file-format`, overriding every module's `log format`.
    log_file_format: Option<String>,
    /// Daemon-wide zero-copy policy: `--zero-copy` / `--no-zero-copy`, else
    /// `OC_RSYNC_ZERO_COPY`, else off. Stamped onto every module.
    zero_copy_policy: fast_io::ZeroCopyPolicy,
    pub(super) niceness: core::niceness::PriorityOptions,
    /// Daemon-wide `timeout`, read as the GLOBAL value rather than a module
    /// default.
    ///
    /// upstream: clientserver.c:1535 - `set_daemon_handshake_timeout(
    /// daemon_handshake_timeout(-1))` bounds the pre-module handshake with
    /// `lp_timeout(-1)`, the global value, before any module is selected.
    /// `None` is upstream's `timeout <= 0`: no configured bound, so the phase
    /// takes the built-in `DAEMON_HANDSHAKE_TIMEOUT`.
    daemon_timeout: Option<NonZeroU64>,
    global_refuse_options: Option<Vec<String>>,
    global_secrets_file: Option<PathBuf>,
    global_secrets_from_config: bool,
    global_secrets_from_cli: bool,
    pid_file: Option<PathBuf>,
    pid_file_from_config: bool,
    reverse_lookup: bool,
    reverse_lookup_configured: bool,
    lock_file: Option<PathBuf>,
    lock_file_from_config: bool,
    /// Resolved certificate/key paths the QUIC listener presents, from the
    /// `quic cert file` / `quic key file` global directives (oc extension).
    ///
    /// Per-listener identity, so both are global-only (a module-scoped use is a
    /// config error). Consumed through `resolve_quic_identity` when the accept
    /// loop starts the QUIC listener. See docs/design/quic-transport-policy.md.
    #[cfg(feature = "quic")]
    quic_cert_file: Option<PathBuf>,
    #[cfg(feature = "quic")]
    quic_key_file: Option<PathBuf>,
    /// Client-auth CA path from the `quic client ca file` global directive (oc
    /// extension). When set, the QUIC listener requires and verifies a client
    /// certificate against this CA bundle (mutual TLS); unset (the default), no
    /// client certificate is requested and behaviour is unchanged. Global-only,
    /// like the QUIC identity directives.
    #[cfg(feature = "quic")]
    quic_client_ca_file: Option<PathBuf>,
    /// QUIC listener port from the `quic port` global directive (oc extension).
    ///
    /// `None` means the QUIC listener shares the daemon TCP `port` (873 by
    /// default); a value here overrides that independently. A `quic port = 0`
    /// coerces to the well-known rsync port 873, mirroring the `--port 0` /
    /// `port = 0` coercion in `parsing.rs`. Global-only, like the QUIC identity
    /// directives. See docs/design/quic-transport-policy.md.
    #[cfg(feature = "quic")]
    quic_port: Option<u16>,
    /// QUIC Retry policy from the `quic retry` global directive (oc
    /// extension). `None` means unset: the listener uses the default, Retry
    /// under load. Global-only, like the other QUIC directives.
    #[cfg(feature = "quic")]
    quic_retry: Option<rsync_io::quic::RetryPolicy>,
    /// QUIC listener addresses from the `quic address` global directive (oc
    /// extension). `None` means the QUIC listener binds the TCP listener's
    /// addresses (dual-stack by default). Global-only.
    #[cfg(feature = "quic")]
    quic_address: Option<Vec<IpAddr>>,
    global_incoming_chmod: Option<String>,
    global_outgoing_chmod: Option<String>,
    syslog_facility: Option<String>,
    syslog_facility_from_config: bool,
    syslog_tag: Option<String>,
    syslog_tag_from_config: bool,
    /// Resolved numeric uid the daemon process should drop to after binding.
    ///
    /// upstream: daemon-parm.txt:6 `daemon uid`, resolved and applied per
    /// connection in `start_daemon()` (clientserver.c:1606-1619). Deviation from
    /// upstream: resolved from a username or numeric string at config load time;
    /// a name that does not resolve goes to `unresolved_daemon_id`.
    daemon_uid: Option<u32>,
    /// Resolved numeric gid the daemon process should drop to after binding.
    ///
    /// upstream: daemon-parm.txt:5 `daemon gid`, resolved and applied per
    /// connection in `start_daemon()` (clientserver.c:1593-1605). Deviation from
    /// upstream: resolved from a group name or numeric string at config load time;
    /// a name that does not resolve goes to `unresolved_daemon_id`.
    daemon_gid: Option<u32>,
    /// The `daemon gid` or `daemon uid` value that names no group or user,
    /// the gid taking precedence because upstream checks it first.
    ///
    /// upstream: clientserver.c:1593-1619 `start_daemon()` resolves both per
    /// connection, so a name that does not resolve leaves the daemon running
    /// and refuses every connection before the greeting.
    unresolved_daemon_id: Option<UnresolvedId>,
    listen_backlog: Option<u32>,
    listen_backlog_from_config: bool,
    /// TCP port from the `port` global config parameter.
    ///
    /// upstream: daemon-parm.txt:13 `INTEGER rsync_port|port 0`, a global.
    /// When set, overrides the default listening port unless CLI `--port` was given.
    rsync_port: Option<u16>,
    /// Raw socket options string from the `socket options` global parameter.
    ///
    /// upstream: daemon-parm.txt:10 `socket options` STRING. Comma-separated list
    /// of TCP/IP socket options (e.g., `TCP_NODELAY`, `SO_KEEPALIVE`,
    /// `SO_SNDBUF=65536`) applied to the daemon listener socket.
    socket_options: Option<String>,
    socket_options_from_config: bool,
    /// `--sockopts`, which replaces the config's `socket options` entirely.
    ///
    /// upstream: options.c:941 in `long_daemon_options`.
    sockopts: Option<String>,
    /// TCP Fast Open mode applied to the daemon listener and accepted
    /// client sockets. Defaults to [`TcpFastOpenMode::Auto`] which enables
    /// TFO on platforms that support it and silently skips elsewhere.
    /// Wire-compatible with upstream rsync: this option is an oc-rsync
    /// perf improvement that touches only kernel socket behaviour.
    tcp_fastopen: TcpFastOpenMode,
    /// Whether incoming connections require a PROXY protocol header.
    ///
    /// upstream: daemon-parm.txt:15 `BOOL proxy_protocol False`, a global.
    proxy_protocol: bool,
    /// Addresses whose PROXY protocol header the daemon is willing to believe.
    ///
    /// upstream: daemon-parm.txt:9 `STRING proxy_protocol_hosts NULL`, a global.
    /// Empty means trust nobody, not trust everybody (access.c:388-389).
    proxy_protocol_hosts: Vec<HostPattern>,
    /// Directory the daemon chroots into before serving connections.
    ///
    /// upstream: daemon-parm.txt:4 `STRING daemon_chroot NULL`, applied per
    /// connection by `start_daemon()` (clientserver.c:1566-1592). Deviation from
    /// upstream: oc chroots once, before the accept loop.
    daemon_chroot: Option<PathBuf>,
    detach: bool,
    /// Path to the config file loaded at startup, retained for SIGHUP reload.
    ///
    /// When the daemon receives SIGHUP, this path is re-read and re-parsed so
    /// new connections pick up module definition changes without a restart.
    /// `None` when no config file was loaded (all modules from CLI flags).
    config_path: Option<PathBuf>,
    /// `--dparam`/`-M` overrides (`name=value`), applied to every config file
    /// this daemon parses, including a SIGHUP reload.
    ///
    /// upstream: options.c:1808-1818 collects them into `dparam_list`.
    dparams: Vec<String>,
    /// CLI verbosity counter incremented per `-v` / `--verbose` flag.
    ///
    /// upstream: options.c:947 - `{"verbose", 'v', POPT_ARG_NONE, 0, 'v', 0, 0}`
    /// in `long_daemon_options`. Stacked `-vv` / `-vvv` increment the same
    /// counter; `--no-verbose` / `--no-v` (options.c:948-949) reset it to zero.
    pub(crate) verbosity: u8,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            brand: Brand::Oc,
            bind_address: DEFAULT_BIND_ADDRESS,
            port: DEFAULT_PORT,
            max_sessions: None,
            max_connections: None,
            modules: Vec::new(),
            motd_lines: Vec::new(),
            bandwidth_limit: None,
            address_family: None,
            family_from_address: false,
            dual_stack: false,
            bind_address_overridden: false,
            bind_address_failure: None,
            port_overridden: false,
            log_file: None,
            log_file_format: None,
            log_file_from_config: false,
            zero_copy_policy: fast_io::ZeroCopyPolicy::Auto,
            niceness: core::niceness::PriorityOptions::default(),
            daemon_timeout: None,
            global_refuse_options: None,
            global_secrets_file: None,
            global_secrets_from_config: false,
            global_secrets_from_cli: false,
            pid_file: None,
            pid_file_from_config: false,
            reverse_lookup: true,
            reverse_lookup_configured: false,
            lock_file: None,
            lock_file_from_config: false,
            #[cfg(feature = "quic")]
            quic_cert_file: None,
            #[cfg(feature = "quic")]
            quic_key_file: None,
            #[cfg(feature = "quic")]
            quic_client_ca_file: None,
            #[cfg(feature = "quic")]
            quic_port: None,
            #[cfg(feature = "quic")]
            quic_retry: None,
            #[cfg(feature = "quic")]
            quic_address: None,
            global_incoming_chmod: None,
            global_outgoing_chmod: None,
            syslog_facility: None,
            syslog_facility_from_config: false,
            syslog_tag: None,
            syslog_tag_from_config: false,
            daemon_uid: None,
            daemon_gid: None,
            unresolved_daemon_id: None,
            listen_backlog: None,
            listen_backlog_from_config: false,
            rsync_port: None,
            socket_options: None,
            socket_options_from_config: false,
            sockopts: None,
            tcp_fastopen: TcpFastOpenMode::Auto,
            proxy_protocol: false,
            proxy_protocol_hosts: Vec::new(),
            daemon_chroot: None,
            detach: cfg!(unix),
            config_path: None,
            dparams: Vec::new(),
            verbosity: 0,
        }
    }
}
