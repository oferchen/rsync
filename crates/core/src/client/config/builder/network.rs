use super::{
    AddressMode, BindAddress, ClientConfigBuilder, IconvSetting, OsString, PathBuf, SystemTime,
    TcpFastOpenMode, TransferTimeout,
};

impl ClientConfigBuilder {
    /// Configures the local bind address applied to network transports.
    #[must_use]
    #[doc(alias = "--address")]
    pub fn bind_address(mut self, address: Option<BindAddress>) -> Self {
        self.bind_address = address;
        self
    }

    /// Configures socket options that should be forwarded to network transports.
    #[must_use]
    #[doc(alias = "--sockopts")]
    pub fn sockopts(mut self, sockopts: Option<OsString>) -> Self {
        self.sockopts = sockopts;
        self
    }

    /// Sets the `--port=PORT` default used when a daemon target names no port.
    ///
    /// upstream: `options.c:855` stores `--port` in `rsync_port`, which
    /// `main.c:1609-1612` keeps unless the operand carried its own `:port`.
    #[must_use]
    #[doc(alias = "--port")]
    pub const fn daemon_port(mut self, port: Option<u16>) -> Self {
        self.daemon_port = port;
        self
    }

    /// Selects the transport that carries the daemon protocol.
    ///
    /// [`Transport::Quic`](crate::client::Transport::Quic) is chosen by `--quic`
    /// or a `quic://` target and hard-fails if the QUIC connection cannot be
    /// established (never falling back to TCP). The default is
    /// [`Transport::Tcp`](crate::client::Transport::Tcp). Available only under
    /// the `quic` feature.
    #[cfg(feature = "quic")]
    #[must_use]
    #[doc(alias = "--quic")]
    pub const fn daemon_transport(mut self, transport: crate::client::Transport) -> Self {
        self.daemon_transport = transport;
        self
    }

    /// Sets the `--quic-ca` private CA bundle used to verify the daemon's QUIC
    /// certificate.
    ///
    /// The bundle is the only QUIC trust anchor: `None` (the default) refuses
    /// every QUIC dial, since there is no default trust. Available only under
    /// the `quic` feature.
    #[cfg(feature = "quic")]
    #[must_use]
    #[doc(alias = "--quic-ca")]
    pub fn quic_ca(mut self, path: Option<PathBuf>) -> Self {
        self.quic_ca = path;
        self
    }

    /// Sets the `--quic-cert` / `--quic-key` client certificate the client
    /// presents to the daemon for mutual TLS.
    ///
    /// Both `None` (the default) presents no client certificate, so the QUIC
    /// handshake is byte-identical to a client without mutual TLS. Both set
    /// presents the certificate chain in `cert` with the private key in `key`
    /// (rustls `with_client_auth_cert`). The pair travels together as one config
    /// shape; both-or-neither is enforced at connect time. Available only under
    /// the `quic` feature.
    #[cfg(feature = "quic")]
    #[must_use]
    #[doc(alias = "--quic-cert")]
    #[doc(alias = "--quic-key")]
    pub fn quic_client_cert(mut self, cert: Option<PathBuf>, key: Option<PathBuf>) -> Self {
        self.quic_cert = cert;
        self.quic_key = key;
        self
    }

    /// Sets the `--quic-cc` congestion controller for the client's QUIC
    /// endpoint.
    ///
    /// `None` (the default) defers to `OC_RSYNC_QUIC_CC` and then the built-in
    /// default (BBR). This is a client-local transport tuning knob; it never
    /// affects the daemon's own endpoint or the forwarded server arguments.
    /// Available only under the `quic` feature.
    #[cfg(feature = "quic")]
    #[must_use]
    #[doc(alias = "--quic-cc")]
    pub const fn quic_cc(mut self, cc: Option<rsync_io::quic::CongestionAlgorithm>) -> Self {
        self.quic_cc = cc;
        self
    }

    /// Sets the `--quic-window` flow-control window (bytes) for the client's
    /// QUIC endpoint.
    ///
    /// `None` (the default) defers to `OC_RSYNC_QUIC_WINDOW` and then the
    /// built-in default. This is a client-local transport tuning knob; it never
    /// affects the daemon's own endpoint or the forwarded server arguments.
    /// Available only under the `quic` feature.
    #[cfg(feature = "quic")]
    #[must_use]
    #[doc(alias = "--quic-window")]
    pub const fn quic_window(mut self, bytes: Option<u64>) -> Self {
        self.quic_window = bytes;
        self
    }

    /// Sets the `--quic-cipher` cipher-suite family override for the client's
    /// QUIC handshake.
    ///
    /// `None` (the default) keeps the CPU-adaptive default (AES-GCM first on
    /// hosts with hardware AES, ChaCha20-Poly1305 first otherwise). `Some`
    /// restricts the negotiable TLS 1.3 suites to the chosen family. This is a
    /// client-local knob; it never affects the daemon's own endpoint or the
    /// forwarded server arguments. Available only under the `quic` feature.
    #[cfg(feature = "quic")]
    #[must_use]
    #[doc(alias = "--quic-cipher")]
    pub const fn quic_cipher(mut self, cipher: Option<rsync_io::quic::QuicCipher>) -> Self {
        self.quic_cipher = cipher;
        self
    }

    /// Configures the TCP Fast Open mode applied to daemon and client sockets.
    ///
    /// `auto` (the default) enables TFO opportunistically on platforms that
    /// support it. `on` requests TFO unconditionally and surfaces a startup
    /// warning when the platform lacks support. `off` disables TFO.
    #[must_use]
    #[doc(alias = "--tcp-fastopen")]
    pub const fn tcp_fastopen(mut self, mode: TcpFastOpenMode) -> Self {
        self.tcp_fastopen = mode;
        self
    }

    builder_setter! {
        /// Controls whether blocking I/O should be forced for remote shells.
        #[doc(alias = "--blocking-io")]
        #[doc(alias = "--no-blocking-io")]
        blocking_io: Option<bool>,

        /// Sets the timeout configuration that should apply to network transfers.
        #[doc(alias = "--timeout")]
        timeout: TransferTimeout,

        /// Configures the connection timeout applied to network handshakes.
        #[doc(alias = "--contimeout")]
        connect_timeout: TransferTimeout,

        /// Selects the preferred address family for network operations.
        #[doc(alias = "--ipv4")]
        #[doc(alias = "--ipv6")]
        address_mode: AddressMode,

        /// Overrides automatic AES-GCM cipher selection for SSH connections.
        ///
        /// `Some(true)` forces AES-GCM regardless of hardware detection,
        /// `Some(false)` disables automatic cipher selection entirely,
        /// `None` (default) uses runtime hardware detection.
        #[doc(alias = "--aes")]
        prefer_aes_gcm: Option<bool>,

        /// Enables or disables protect-args (secluded-args) for SSH connections.
        ///
        /// When `Some(true)`, arguments are sent over stdin after the SSH
        /// connection is established instead of on the remote command line.
        /// When `Some(false)`, protect-args is explicitly disabled.
        /// When `None`, the default behavior applies.
        #[doc(alias = "--protect-args")]
        #[doc(alias = "--secluded-args")]
        #[doc(alias = "-s")]
        protect_args: Option<bool>,

        /// Sets the `old_style_args` level for remote shells.
        ///
        /// `Some(1)` (a single `--old-args`) stops shell-escaping filename
        /// arguments, preserving pre-3.0 behaviour where spaces in a remote path
        /// are split by `eval`. `Some(2)` (doubled `--old-args`) additionally
        /// disables every safe_arg escape. `Some(0)` explicitly disables old-args
        /// (`--no-old-args`); `None` uses the default (disabled unless
        /// `RSYNC_OLD_ARGS` is set).
        ///
        /// upstream: options.c:1791 OPT_OLD_ARGS, options.c:2758 safe_arg().
        #[doc(alias = "--old-args")]
        #[doc(alias = "--no-old-args")]
        old_args: Option<u8>,
    }

    /// Configures the embedded SSH transport options.
    ///
    /// These options override `SshConfig` defaults when the `embedded-ssh`
    /// feature is enabled and the transfer target uses an `ssh://` URL.
    #[cfg(feature = "embedded-ssh")]
    #[must_use]
    pub fn embedded_ssh_config(
        mut self,
        config: Option<super::super::client::EmbeddedSshOptions>,
    ) -> Self {
        self.embedded_ssh_config = config;
        self
    }

    /// Configures the deadline at which the transfer should stop.
    #[must_use]
    #[doc(alias = "--stop-after")]
    #[doc(alias = "--stop-at")]
    pub const fn stop_at(mut self, deadline: Option<SystemTime>) -> Self {
        self.stop_deadline = deadline;
        self
    }

    /// Configures the command used to reach rsync:// daemons.
    #[must_use]
    #[doc(alias = "--connect-program")]
    pub fn connect_program(mut self, program: Option<OsString>) -> Self {
        self.connect_program = program;
        self
    }

    /// Configures the iconv charset conversion behaviour forwarded to downstream transports.
    #[must_use]
    #[doc(alias = "--iconv")]
    pub fn iconv(mut self, setting: IconvSetting) -> Self {
        self.iconv = setting;
        self
    }

    /// Sets extra options to forward to the remote rsync process.
    ///
    /// Each entry in the iterator is a complete option string (e.g. `--bwlimit=100`)
    /// that will be appended verbatim to the server command line after all
    /// locally-derived arguments. Mirrors upstream `options.c:server_options()`
    /// which appends `remote_options[]` at the end of the server args.
    ///
    /// # Example
    /// ```
    /// # use core::client::ClientConfig;
    /// let config = ClientConfig::builder()
    ///     .remote_options(vec!["--bwlimit=100", "--compress-level=1"])
    ///     .build();
    /// ```
    #[must_use]
    #[doc(alias = "--remote-option")]
    #[doc(alias = "-M")]
    pub fn remote_options<I, S>(mut self, opts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.remote_options = opts.into_iter().map(Into::into).collect();
        self
    }

    /// Configures a custom remote shell command for SSH transfers.
    ///
    /// This method accepts an iterable of command arguments where the first element
    /// is the program name and subsequent elements are its arguments.
    ///
    /// # Example
    /// ```
    /// # use core::client::ClientConfig;
    /// let config = ClientConfig::builder()
    ///     .set_remote_shell(vec!["ssh", "-p", "2222", "-i", "/path/to/key"])
    ///     .build();
    /// ```
    #[must_use]
    #[doc(alias = "--rsh")]
    #[doc(alias = "-e")]
    pub fn set_remote_shell<I, S>(mut self, spec: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.remote_shell = Some(spec.into_iter().map(Into::into).collect());
        self
    }

    /// Marks the remote shell as the `RSYNC_RSH` default rather than an
    /// explicit `--rsh`/`-e`.
    ///
    /// A default shell is used when a remote shell is spawned, but it does not
    /// route a daemon operand (`host::module`, `rsync://`) through one.
    ///
    /// upstream: main.c:540-542 reads `RSYNC_RSH` only inside `do_cmd()`;
    /// main.c:1505 picks daemon-over-remote-shell from `shell_cmd` (`-e`) alone.
    #[must_use]
    pub const fn remote_shell_from_env(mut self, from_env: bool) -> Self {
        self.remote_shell_from_env = from_env;
        self
    }

    /// Configures the path to the remote rsync binary.
    ///
    /// This overrides the default "rsync" command used on the remote host.
    ///
    /// # Example
    /// ```
    /// # use core::client::ClientConfig;
    /// let config = ClientConfig::builder()
    ///     .set_rsync_path("/opt/rsync/bin/rsync")
    ///     .build();
    /// ```
    #[must_use]
    #[doc(alias = "--rsync-path")]
    pub fn set_rsync_path<S: Into<OsString>>(mut self, path: S) -> Self {
        self.rsync_path = Some(path.into());
        self
    }

    /// Configures the OpenSSH ProxyJump hosts forwarded to `ssh -J`.
    ///
    /// Accepts a comma-separated list of `[user@]host[:port]` entries which is
    /// forwarded verbatim to the SSH command line before the destination
    /// operand. `None` (the default) leaves SSH to honour the user's
    /// `ssh_config` `ProxyJump` settings.
    #[must_use]
    #[doc(alias = "--jump-host")]
    #[doc(alias = "-J")]
    pub fn set_jump_hosts<S: Into<OsString>>(mut self, value: Option<S>) -> Self {
        self.jump_hosts = value.map(Into::into).filter(|v| !v.is_empty());
        self
    }

    /// Sets the early-input file path.
    ///
    /// When set, rsync reads from this file immediately before the transfer
    /// starts and makes the content available to the remote rsync process via
    /// the `RSYNC_EARLY_INPUT` environment variable.
    #[must_use]
    #[doc(alias = "--early-input")]
    pub fn early_input(mut self, path: Option<PathBuf>) -> Self {
        self.early_input = path;
        self
    }

    /// Forces a specific protocol version for daemon handshake negotiation.
    ///
    /// When set, the client advertises this version instead of
    /// `ProtocolVersion::NEWEST`, clamping the negotiation ceiling. This
    /// mirrors the upstream `--protocol` flag.
    #[must_use]
    #[doc(alias = "--protocol")]
    pub const fn protocol_version(mut self, version: Option<protocol::ProtocolVersion>) -> Self {
        self.protocol_version = version;
        self
    }
}
