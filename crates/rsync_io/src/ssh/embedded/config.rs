//! SSH configuration for the embedded transport.
//!
//! Provides `SshConfig` with sensible defaults and a builder API for
//! programmatic construction, plus `from_url()` for parsing `ssh://` URLs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use url::Url;

use super::error::SshError;
use super::ssh_config::{
    ResolvedHost, resolve_host_files_with_remote_user,
    resolve_host_with_remote_user as resolve_ssh_config_host_with_user,
};
use super::types::{IpPreference, StrictHostKeyChecking};
use crate::ssh::config_files::config_files;
use crate::ssh::config_options::AddressFamily;

/// Default SSH port.
const DEFAULT_PORT: u16 = 22;

/// Default connection timeout in seconds.
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 30;

/// Default keepalive interval in seconds.
const DEFAULT_KEEPALIVE_INTERVAL_SECS: u64 = 60;

/// Default keepalive max count before disconnect.
const DEFAULT_KEEPALIVE_MAX_COUNT: u32 = 3;

/// Default interactive password-prompt count.
/// upstream: openssh/readconf.c:2xxx `fill_default_options()` leaves
/// `number_of_password_prompts` at 3 when no directive sets it.
const DEFAULT_PASSWORD_PROMPTS: u32 = 3;

/// Configuration for an embedded SSH connection.
///
/// Holds all parameters needed to establish and maintain an SSH session.
/// Use `Default::default()` for sensible defaults or the builder methods
/// to customize individual fields. For `ssh://` URLs, use `from_url()`.
///
/// # Examples
///
/// Builder-style construction:
///
/// ```no_run
/// use rsync_io::ssh::embedded::SshConfig;
/// use std::time::Duration;
///
/// let mut cfg = SshConfig::default();
/// cfg.host("example.com")
///    .port(2222)
///    .username("deploy")
///    .connect_timeout(Duration::from_secs(10));
/// ```
///
/// Parsing from an SSH URL:
///
/// ```no_run
/// use rsync_io::ssh::embedded::SshConfig;
///
/// let (cfg, remote_path) = SshConfig::from_url("ssh://user@host/~/data").unwrap();
/// assert_eq!(cfg.host, "host");
/// assert_eq!(remote_path, "~/data");
/// ```
#[derive(Debug, Clone)]
pub struct SshConfig {
    /// Remote hostname or IP address.
    pub host: String,
    /// Remote port number.
    pub port: u16,
    /// Username for authentication. `None` defers to the system default.
    pub username: Option<String>,
    /// Password for password-based authentication.
    pub password: Option<String>,
    /// Paths to SSH private key files, tried in order.
    pub identity_files: Vec<PathBuf>,
    /// Whether an `IdentitiesOnly yes` directive restricts the keys that may
    /// be offered to those derived from `identity_files`.
    ///
    /// This gates the SSH agent as well: an agent key is offered only when it
    /// matches the public key of a configured identity file. It is not a
    /// directive to discard the identity list.
    /// upstream: openssh/sshconnect2.c:1753 `pubkey_prepare()`.
    pub identities_only: bool,
    /// Whether to attempt authentication via an SSH agent.
    pub use_agent: bool,
    /// Explicit SSH agent socket from an `IdentityAgent` directive. `None`
    /// uses `SSH_AUTH_SOCK`. The literal `"SSH_AUTH_SOCK"` forces the
    /// environment variable; `"none"` disables agent authentication; any
    /// other value is treated as a Unix-domain socket path. Honoured only on
    /// Unix, where the embedded transport supports agent auth.
    pub identity_agent: Option<String>,
    /// Cipher preference list. `None` uses hardware-detected defaults.
    pub ciphers: Option<Vec<String>>,
    /// `Ciphers` from ssh_config, the raw `[+-^]list`. Composed against the
    /// transport's defaults at connect time; [`Self::ciphers`] wins over it.
    /// upstream: openssh/readconf.c:1593.
    pub cipher_spec: Option<String>,
    /// `MACs` from ssh_config, the raw `[+-^]list`.
    /// upstream: openssh/readconf.c:1610.
    pub mac_spec: Option<String>,
    /// `KexAlgorithms` from ssh_config, the raw `[+-^]list`.
    /// upstream: openssh/readconf.c:1627.
    pub kex_spec: Option<String>,
    /// `HostKeyAlgorithms` from ssh_config, the raw `[+-^]list`.
    /// upstream: openssh/readconf.c:1645.
    pub host_key_spec: Option<String>,
    /// `RekeyLimit` bytes (`0` is `default`). `None` keeps the transport's
    /// own limit. upstream: openssh/readconf.c:1362.
    pub rekey_limit: Option<i64>,
    /// `RekeyLimit` interval in seconds (`0` disables time-based re-keying).
    /// `None` keeps the transport's own interval.
    pub rekey_interval: Option<u32>,
    /// TCP connect timeout.
    pub connect_timeout: Duration,
    /// Interval between keepalive packets. `None` disables keepalives.
    pub keepalive_interval: Option<Duration>,
    /// Number of missed keepalives before disconnecting.
    pub keepalive_max_count: u32,
    /// Path to the known hosts file. `None` disables host key storage.
    /// The default single user file, used only when no `UserKnownHostsFile`
    /// directive supplied an explicit list.
    pub known_hosts_file: Option<PathBuf>,
    /// `UserKnownHostsFile` list. `None` falls back to [`Self::known_hosts_file`];
    /// `Some(list)` is the ordered per-user files (empty means the user list
    /// was explicitly disabled with `none`). The first entry is the file new
    /// keys are learned into. upstream: openssh/readconf.c:243.
    pub user_known_hosts_files: Option<Vec<PathBuf>>,
    /// `GlobalKnownHostsFile` list, consulted for verification only, never
    /// written. Empty by default. upstream: openssh/readconf.c:242.
    pub global_known_hosts_files: Vec<PathBuf>,
    /// `HashKnownHosts` - whether a newly learned entry is written hashed.
    /// upstream: openssh/readconf.c:264.
    pub hash_known_hosts: bool,
    /// `HostKeyAlias` - the name used to look up and store the host key
    /// instead of the connection hostname. upstream: openssh/readconf.c:237.
    pub host_key_alias: Option<String>,
    /// `CheckHostIP` - whether the host key is additionally verified against
    /// the server's resolved IP address. upstream: openssh/readconf.c:238.
    pub check_host_ip: bool,
    /// `RevokedHostKeys` - a file of revoked host keys; a listed server key
    /// is rejected. upstream: openssh/readconf.c:290.
    pub revoked_host_keys: Option<PathBuf>,
    /// Host key verification policy.
    pub strict_host_key_checking: StrictHostKeyChecking,
    /// IP version preference for DNS resolution.
    pub ip_preference: IpPreference,
    /// `ProxyCommand` template (may still contain `%h`/`%p`/`%r` tokens),
    /// run through a shell with its stdio replacing the direct TCP socket.
    /// `None`, or the literal `none`, means a direct connection.
    /// upstream: openssh/sshconnect.c:222 `ssh_proxy_connect`.
    pub proxy_command: Option<String>,
    /// `ProxyJump` chain, `[user@]host[:port][,...]`. Lowered to an
    /// equivalent `ProxyCommand` at dial time (openssh/ssh.c:1310-1360).
    /// Ignored when `proxy_command` is already set.
    pub jump_hosts: Option<String>,
    /// `ProxyUseFdpass yes` - the `ProxyCommand` passes back a connected file
    /// descriptor rather than piping through stdio. The embedded transport
    /// cannot express fd-passing (russh dials over a byte stream), so a
    /// `true` here is surfaced as an error at dial time rather than silently
    /// ignored. upstream: openssh/sshconnect.c:151 `ssh_proxy_fdpass_connect`.
    pub proxy_use_fdpass: bool,
    /// Whether public-key authentication (agent and identity files) may be
    /// attempted. `PubkeyAuthentication no` turns it off.
    /// upstream: openssh/readconf.c:1264, default `SSH_PUBKEY_AUTH_ALL`.
    pub pubkey_authentication: bool,
    /// Whether password authentication may be attempted.
    /// `PasswordAuthentication no` turns it off.
    /// upstream: openssh/readconf.c:1252, default on.
    pub password_authentication: bool,
    /// The order the transport offers authentication methods in, most
    /// preferred first, from a `PreferredAuthentications` directive. `None`
    /// uses the transport's default order (public-key then password). Method
    /// names the transport does not implement are skipped.
    /// upstream: openssh/readconf.c:1460.
    pub preferred_authentications: Option<Vec<String>>,
    /// When on (`BatchMode yes`), never prompt interactively for a password
    /// or key passphrase. upstream: openssh/readconf.c:1281, default off.
    pub batch_mode: bool,
    /// How many times the transport may prompt for a password on the
    /// controlling terminal before abandoning the method.
    /// upstream: openssh/readconf.c:1312, default 3.
    pub number_of_password_prompts: u32,
    /// The host token the user typed, recorded when an ssh_config load runs
    /// so the `%n` token and the `%k` fallback expand against the ALIAS
    /// rather than the (possibly `Hostname`-rewritten) connect target.
    /// upstream: openssh/ssh.c:1426-1430 keeps `host_arg` beside `host`.
    /// `None` when no config was applied; the connect target then doubles
    /// as the alias, which is exact because no rewrite happened.
    pub host_alias: Option<String>,
}

/// Returns the default identity file paths under `~/.ssh/`.
fn default_identity_files() -> Vec<PathBuf> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let ssh_dir = home.join(".ssh");
    vec![
        ssh_dir.join("id_ed25519"),
        ssh_dir.join("id_rsa"),
        ssh_dir.join("id_ecdsa"),
    ]
}

/// Returns the default known hosts file path.
fn default_known_hosts_file() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".ssh").join("known_hosts"))
}

/// Cross-platform home directory lookup.
fn home_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: DEFAULT_PORT,
            username: None,
            password: None,
            identity_files: default_identity_files(),
            // upstream: openssh/readconf.c:2905 fill_default_options() leaves
            // `IdentitiesOnly` off unless a directive turns it on.
            identities_only: false,
            use_agent: true,
            identity_agent: None,
            ciphers: None,
            cipher_spec: None,
            mac_spec: None,
            kex_spec: None,
            host_key_spec: None,
            rekey_limit: None,
            rekey_interval: None,
            connect_timeout: Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
            keepalive_interval: Some(Duration::from_secs(DEFAULT_KEEPALIVE_INTERVAL_SECS)),
            keepalive_max_count: DEFAULT_KEEPALIVE_MAX_COUNT,
            known_hosts_file: default_known_hosts_file(),
            user_known_hosts_files: None,
            global_known_hosts_files: Vec::new(),
            // upstream: openssh/readconf.c fill_default_options leaves both
            // off unless a directive turns them on; `CheckHostIP` has
            // defaulted to `no` since OpenSSH 8.5 (openssh/readconf.c:2907).
            hash_known_hosts: false,
            host_key_alias: None,
            check_host_ip: false,
            revoked_host_keys: None,
            strict_host_key_checking: StrictHostKeyChecking::default(),
            ip_preference: IpPreference::default(),
            proxy_command: None,
            jump_hosts: None,
            proxy_use_fdpass: false,
            pubkey_authentication: true,
            password_authentication: true,
            preferred_authentications: None,
            batch_mode: false,
            number_of_password_prompts: DEFAULT_PASSWORD_PROMPTS,
            host_alias: None,
        }
    }
}

impl SshConfig {
    /// Sets the remote hostname or IP address.
    pub fn host(&mut self, host: impl Into<String>) -> &mut Self {
        self.host = host.into();
        self
    }

    /// Sets the remote port number.
    pub fn port(&mut self, port: u16) -> &mut Self {
        self.port = port;
        self
    }

    /// Sets the username for authentication.
    pub fn username(&mut self, username: impl Into<String>) -> &mut Self {
        self.username = Some(username.into());
        self
    }

    /// Sets the password for password-based authentication.
    pub fn password(&mut self, password: impl Into<String>) -> &mut Self {
        self.password = Some(password.into());
        self
    }

    /// Sets the identity file paths to try during key-based authentication.
    pub fn identity_files(&mut self, files: Vec<PathBuf>) -> &mut Self {
        self.identity_files = files;
        self
    }

    /// Sets whether only the configured identities may be offered.
    ///
    /// When enabled, an SSH agent key is offered only if its public key
    /// matches one of [`Self::identity_files`].
    pub fn identities_only(&mut self, identities_only: bool) -> &mut Self {
        self.identities_only = identities_only;
        self
    }

    /// Sets whether to attempt SSH agent authentication.
    pub fn use_agent(&mut self, use_agent: bool) -> &mut Self {
        self.use_agent = use_agent;
        self
    }

    /// Sets the `IdentityAgent` socket. Pass `None` to use `SSH_AUTH_SOCK`.
    pub fn identity_agent(&mut self, identity_agent: Option<String>) -> &mut Self {
        self.identity_agent = identity_agent;
        self
    }

    /// Sets the cipher preference list. Pass `None` for hardware-detected defaults.
    pub fn ciphers(&mut self, ciphers: Option<Vec<String>>) -> &mut Self {
        self.ciphers = ciphers;
        self
    }

    /// Sets the TCP connection timeout.
    pub fn connect_timeout(&mut self, timeout: Duration) -> &mut Self {
        self.connect_timeout = timeout;
        self
    }

    /// Sets the keepalive interval. Pass `None` to disable keepalives.
    pub fn keepalive_interval(&mut self, interval: Option<Duration>) -> &mut Self {
        self.keepalive_interval = interval;
        self
    }

    /// Sets the maximum number of missed keepalives before disconnecting.
    pub fn keepalive_max_count(&mut self, count: u32) -> &mut Self {
        self.keepalive_max_count = count;
        self
    }

    /// Sets the path to the known hosts file. Pass `None` to disable host key storage.
    pub fn known_hosts_file(&mut self, path: Option<PathBuf>) -> &mut Self {
        self.known_hosts_file = path;
        self
    }

    /// Sets the `UserKnownHostsFile` list. Pass `None` to fall back to the
    /// default single [`Self::known_hosts_file`]; an empty vec disables the
    /// user list entirely (the `none` directive).
    pub fn user_known_hosts_files(&mut self, files: Option<Vec<PathBuf>>) -> &mut Self {
        self.user_known_hosts_files = files;
        self
    }

    /// Sets the `GlobalKnownHostsFile` list (consulted for verification only).
    pub fn global_known_hosts_files(&mut self, files: Vec<PathBuf>) -> &mut Self {
        self.global_known_hosts_files = files;
        self
    }

    /// Sets whether newly learned host entries are written hashed.
    pub fn hash_known_hosts(&mut self, hash: bool) -> &mut Self {
        self.hash_known_hosts = hash;
        self
    }

    /// Sets the `HostKeyAlias` used for host-key lookup and storage.
    pub fn host_key_alias(&mut self, alias: Option<String>) -> &mut Self {
        self.host_key_alias = alias;
        self
    }

    /// Sets whether the host key is also checked against the resolved IP.
    pub fn check_host_ip(&mut self, check: bool) -> &mut Self {
        self.check_host_ip = check;
        self
    }

    /// Sets the `RevokedHostKeys` file. A listed server key is rejected.
    pub fn revoked_host_keys(&mut self, path: Option<PathBuf>) -> &mut Self {
        self.revoked_host_keys = path;
        self
    }

    /// Sets the host key verification policy.
    pub fn strict_host_key_checking(&mut self, policy: StrictHostKeyChecking) -> &mut Self {
        self.strict_host_key_checking = policy;
        self
    }

    /// Sets the IP version preference for DNS resolution.
    pub fn ip_preference(&mut self, pref: IpPreference) -> &mut Self {
        self.ip_preference = pref;
        self
    }

    /// Merges directives from the client config-file load order into
    /// this config: the user's `~/.ssh/config` first, then the system
    /// `/etc/ssh/ssh_config`, both feeding one per-keyword claim state
    /// so first-obtained-wins arbitrates across the file boundary
    /// (openssh/ssh.c:561-592 `process_config_files()`). The default
    /// user file is refused when group/world-writable, exactly
    /// upstream's `SSHCONF_CHECKPERM` scope (openssh/ssh.c:583,
    /// openssh/readconf.c:2579-2587); the system file and any missing
    /// file are never permission-checked.
    ///
    /// `host_alias` is the host token the user typed on the command line
    /// (the value before any `Hostname` rewrite) so that wildcard `Host`
    /// patterns match against the same string OpenSSH would see.
    ///
    /// Values already explicitly set on the config win over the files:
    /// only fields left at their URL/default state are overwritten. A
    /// missing or unreadable config file is treated as empty.
    ///
    /// # Errors
    ///
    /// [`SshError::SshConfig`] when a file contains a line real `ssh`
    /// would refuse, and [`SshError::SshConfigPermissions`] when the
    /// default user file fails the owner/permission check. Upstream
    /// aborts the whole load in both cases (openssh/readconf.c:2667,
    /// :2579-2587) rather than continuing with a partial config, so
    /// silently resolving to different connection parameters than `ssh`
    /// would have used is not an option here either.
    pub fn apply_ssh_config(&mut self, host_alias: &str) -> Result<&mut Self, SshError> {
        // The embedded transport has no ssh option argv, so no `-F`
        // override can reach it: the load order is always the default
        // user-then-system pair.
        let resolved = resolve_host_files_with_remote_user(
            &config_files(&[]),
            host_alias,
            self.username.as_deref().unwrap_or(""),
        )?;
        self.merge_resolved_host(&resolved);
        self.expand_use_time_tokens(host_alias)?;
        Ok(self)
    }

    /// Variant of [`Self::apply_ssh_config`] that reads from a caller-supplied
    /// path. Exposed for testing and for callers that ship a non-default
    /// config location. An explicit path behaves like upstream's `-F`:
    /// it is read alone - no system file behind it - and is never
    /// permission-checked (openssh/ssh.c:571-583).
    ///
    /// # Errors
    ///
    /// [`SshError::SshConfig`] when the file contains a line real `ssh`
    /// would refuse.
    pub fn apply_ssh_config_from(
        &mut self,
        path: &Path,
        host_alias: &str,
    ) -> Result<&mut Self, SshError> {
        let resolved = resolve_ssh_config_host_with_user(
            path,
            host_alias,
            self.username.as_deref().unwrap_or(""),
        )?;
        self.merge_resolved_host(&resolved);
        self.expand_use_time_tokens(host_alias)?;
        Ok(self)
    }

    /// Applies OpenSSH's use-time token expansion to the path-valued
    /// options, once the FINAL connection parameters (post-merge host,
    /// port, user, `HostKeyAlias`, jump chain) are known.
    ///
    /// The per-option applicability mirrors ssh.c's own call sites rather
    /// than expanding uniformly: `IdentityFile` takes the default client
    /// token set plus `${ENV}` (openssh/ssh.c:2369-2370), and so do
    /// `IdentityAgent`, `RevokedHostKeys` and `UserKnownHostsFile`
    /// (openssh/ssh.c:1459-1526). `GlobalKnownHostsFile` is deliberately
    /// NOT expanded - upstream only tilde-expands it
    /// (openssh/ssh.c:1751 `tilde_expand_paths`), so a `%` there stays
    /// literal. `ProxyCommand` uses the narrower dial-time set and is
    /// expanded in `connect` instead (openssh/sshconnect.c:89-107).
    fn expand_use_time_tokens(&mut self, host_alias: &str) -> Result<(), SshError> {
        self.host_alias = Some(host_alias.to_owned());
        let info = super::token_expand::ConnInfo::new(
            &self.host,
            host_alias,
            self.port,
            self.username.as_deref(),
            self.host_key_alias.as_deref(),
            self.jump_hosts.as_deref(),
        );
        for path in &mut self.identity_files {
            expand_path_option(&info, path, "IdentityFile")?;
        }
        if let Some(ref mut agent) = self.identity_agent {
            // The sentinel spellings `SSH_AUTH_SOCK` and `none` carry no
            // tokens, so expanding them is the identity - the same holds
            // upstream, which expands the raw string before comparing it
            // against the sentinels (openssh/ssh.c:1497-1506).
            *agent = super::token_expand::default_client_percent_dollar_expand(
                agent,
                &info,
                "IdentityAgent",
            )?;
        }
        if let Some(ref mut files) = self.user_known_hosts_files {
            for path in files.iter_mut() {
                expand_path_option(&info, path, "UserKnownHostsFile")?;
            }
        }
        if let Some(ref mut path) = self.revoked_host_keys {
            expand_path_option(&info, path, "RevokedHostKeys")?;
        }
        Ok(())
    }

    fn merge_resolved_host(&mut self, resolved: &ResolvedHost) {
        // OpenSSH semantics: `Hostname` rewrites the connect target after
        // the alias has been used for `Host` pattern matching, so it must
        // always win over the alias the user typed on the URL.
        if let Some(ref host) = resolved.hostname {
            self.host.clone_from(host);
        }
        // For every other directive, URL/explicit value wins over the
        // file - we only fill in fields the user left at their defaults.
        if self.username.is_none()
            && let Some(ref user) = resolved.user
        {
            self.username = Some(user.clone());
        }
        if self.port == DEFAULT_PORT
            && let Some(port) = resolved.port
        {
            self.port = port;
        }
        // `IdentitiesOnly` restricts which keys may be *offered* - agent keys
        // included - rather than discarding the configured identity list.
        // upstream: openssh/sshconnect2.c:1753 drops an agent key that matched
        // no configured identity when `options.identities_only` is set; nothing
        // upstream empties `options.identity_files` on account of the flag.
        if resolved.identities_only == Some(true) {
            self.identities_only = true;
        }
        // A configured `IdentityFile` replaces the built-in `~/.ssh/id_*`
        // defaults instead of queueing behind them.
        // upstream: openssh/readconf.c:2860 fill_default_options() adds the
        // built-in paths only when no `IdentityFile` was configured. Keeping
        // them here would also widen the `IdentitiesOnly` match set above to
        // keys the user never configured.
        if !resolved.identity_files.is_empty() && self.identity_files == default_identity_files() {
            self.identity_files.clear();
        }
        for ident in &resolved.identity_files {
            if !self.identity_files.contains(ident) {
                self.identity_files.push(ident.clone());
            }
        }
        if self.identity_agent.is_none()
            && let Some(ref agent) = resolved.identity_agent
        {
            self.identity_agent = Some(agent.clone());
        }
        // Same explicit-wins rule as `port`: only a config still at the
        // built-in default takes the file's value. The consumer is the
        // russh connect site, which wraps the TCP dial in this timeout
        // (`tokio::time::timeout` in `embedded::connect`), so a resolved
        // directive changes real connect behaviour rather than being
        // parse-and-drop.
        if self.connect_timeout == Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS)
            && let Some(secs) = resolved.connect_timeout
        {
            self.connect_timeout = Duration::from_secs(u64::from(secs));
        }
        // `AddressFamily` maps onto the transport's DNS-resolution preference,
        // the knob `embedded::resolve` acts on. Upstream's three families
        // are `any`/`inet`/`inet6` (openssh/readconf.c:1016-1021); oc has no
        // "prefer" form, so each maps to the exact-or-unspecified choice.
        // Same explicit-wins rule as the fields above: only a config still at
        // the built-in `Auto` default takes the file's value.
        if self.ip_preference == IpPreference::Auto
            && let Some(family) = resolved.address_family
        {
            self.ip_preference = match family {
                AddressFamily::Any => IpPreference::Auto,
                AddressFamily::Inet => IpPreference::ForceV4,
                AddressFamily::Inet6 => IpPreference::ForceV6,
            };
        }
        // `ServerAliveInterval`/`ServerAliveCountMax` are the russh keepalive
        // knobs `embedded::connect` forwards into the client config. A
        // resolved interval of 0 is upstream's "disable keepalives"
        // (openssh/readconf.c:1916 stores 0, clientloop treats it as off),
        // which the transport models as `None`. Explicit-wins again: only a
        // config still at the built-in defaults takes the file's value.
        if self.keepalive_interval == Some(Duration::from_secs(DEFAULT_KEEPALIVE_INTERVAL_SECS))
            && let Some(secs) = resolved.server_alive_interval
        {
            self.keepalive_interval = if secs == 0 {
                None
            } else {
                Some(Duration::from_secs(u64::from(secs)))
            };
        }
        if self.keepalive_max_count == DEFAULT_KEEPALIVE_MAX_COUNT
            && let Some(count) = resolved.server_alive_count_max
        {
            self.keepalive_max_count = count;
        }
        // `ProxyCommand`/`ProxyJump` share one slot and are mutually
        // exclusive (openssh/readconf.c:1730), so only fill it when neither
        // has already been set on this config. `ProxyCommand` wins over
        // `ProxyJump` when a resolution somehow carried both, matching
        // upstream's precedence (openssh/ssh.c:1305-1310 synthesises the jump
        // command only when no `ProxyCommand` is present).
        if self.proxy_command.is_none() && self.jump_hosts.is_none() {
            if let Some(ref cmd) = resolved.proxy_command {
                self.proxy_command = Some(cmd.clone());
            } else if let Some(ref jump) = resolved.jump_hosts {
                self.jump_hosts = Some(jump.clone());
            }
        }
        if let Some(fdpass) = resolved.proxy_use_fdpass {
            self.proxy_use_fdpass = fdpass;
        }
        // The algorithm lists and `RekeyLimit`: explicit-wins like the
        // fields above. Each spec is composed only at connect time, where
        // the transport's defaults are known (openssh/readconf.c:2976-2997
        // composes at the same late point, in fill_default_options).
        for (slot, value) in [
            (&mut self.cipher_spec, &resolved.ciphers),
            (&mut self.mac_spec, &resolved.macs),
            (&mut self.kex_spec, &resolved.kex_algorithms),
            (&mut self.host_key_spec, &resolved.host_key_algorithms),
        ] {
            if slot.is_none() {
                slot.clone_from(value);
            }
        }
        if self.rekey_limit.is_none() {
            self.rekey_limit = resolved.rekey_limit;
        }
        if self.rekey_interval.is_none() {
            self.rekey_interval = resolved.rekey_interval;
        }
        // The host-key verification family. Explicit-wins, mirroring the
        // fields above: a resolved value fills only a slot the builder/URL
        // left at its default, so a programmatic override is never displaced
        // by the config file. Each field reaches the live verification path
        // through `SshClientHandler`.
        if self.user_known_hosts_files.is_none()
            && let Some(ref files) = resolved.user_known_hosts_files
        {
            self.user_known_hosts_files = Some(files.clone());
        }
        if self.global_known_hosts_files.is_empty()
            && let Some(ref files) = resolved.global_known_hosts_files
        {
            self.global_known_hosts_files.clone_from(files);
        }
        if let Some(hash) = resolved.hash_known_hosts {
            self.hash_known_hosts = hash;
        }
        if self.host_key_alias.is_none()
            && let Some(ref alias) = resolved.host_key_alias
        {
            self.host_key_alias = Some(alias.clone());
        }
        if let Some(check) = resolved.check_host_ip {
            self.check_host_ip = check;
        }
        if self.revoked_host_keys.is_none()
            && let Some(ref path) = resolved.revoked_host_keys
        {
            self.revoked_host_keys = Some(path.clone());
        }
        // Authentication-control family. None of these has a URL or builder
        // spelling, so a resolved value always applies; the reader has
        // already enforced first-obtained-wins across the config load, so the
        // first active line's value is what arrives here.
        if let Some(pubkey) = resolved.pubkey_authentication {
            self.pubkey_authentication = pubkey;
        }
        if let Some(password) = resolved.password_authentication {
            self.password_authentication = password;
        }
        if self.preferred_authentications.is_none()
            && let Some(ref list) = resolved.preferred_authentications
        {
            // Split the comma list into the ordered method names the auth
            // planner walks, dropping empty entries so `,,password` cannot
            // introduce a blank method (openssh/readconf.c:1460 stores the
            // raw string; `authmethods_get` splits it on `,`).
            let methods: Vec<String> = list
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if !methods.is_empty() {
                self.preferred_authentications = Some(methods);
            }
        }
        if let Some(batch) = resolved.batch_mode {
            self.batch_mode = batch;
        }
        if let Some(prompts) = resolved.number_of_password_prompts {
            self.number_of_password_prompts = prompts;
        }
        // The three directives the transport resolves but has no live knob
        // for: surface each as a debug notice rather than dropping it
        // silently. The embedded transport implements no keyboard-interactive
        // method, offers no certificates, and enforces no RSA-size floor.
        if resolved.kbd_interactive_authentication == Some(false) {
            logging::debug_log!(
                Io,
                1,
                "ssh_config KbdInteractiveAuthentication no: the embedded transport performs no keyboard-interactive authentication in any case"
            );
        }
        if !resolved.certificate_files.is_empty() {
            logging::debug_log!(
                Io,
                1,
                "ssh_config CertificateFile: {} certificate(s) configured, but the embedded transport does not offer certificates",
                resolved.certificate_files.len()
            );
        }
        if let Some(bits) = resolved.required_rsa_size {
            logging::debug_log!(
                Io,
                1,
                "ssh_config RequiredRSASize {bits}: the embedded transport does not enforce a minimum RSA key size"
            );
        }
    }

    /// Parses an `ssh://` URL into an `SshConfig` and remote path.
    ///
    /// Accepted formats:
    /// - `ssh://host/path`
    /// - `ssh://user@host/path`
    /// - `ssh://user:password@host/path`
    /// - `ssh://host:2222/path`
    /// - `ssh://user@[::1]:22/path` (IPv6 bracket notation)
    /// - `ssh://user@host/~/relative` (home-relative path)
    ///
    /// Returns `(config, remote_path)` where `remote_path` is the decoded path
    /// component. A leading `/~/` is converted to `~/` for home-relative paths.
    /// Fields not present in the URL (ciphers, timeouts, etc.) use `Default`
    /// values.
    ///
    /// # Errors
    ///
    /// Returns `SshError::UrlParse` for malformed URLs, or `SshError::InvalidUrl`
    /// when the scheme is not `ssh://` or the host/path is empty.
    pub fn from_url(url_str: &str) -> Result<(Self, String), SshError> {
        let parsed = Url::parse(url_str)?;

        if parsed.scheme() != "ssh" {
            return Err(SshError::InvalidUrl {
                reason: format!("expected ssh:// scheme, got {}://", parsed.scheme()),
            });
        }

        let raw_host = parsed.host_str().ok_or_else(|| SshError::InvalidUrl {
            reason: "missing host".to_owned(),
        })?;
        if raw_host.is_empty() {
            return Err(SshError::InvalidUrl {
                reason: "empty host".to_owned(),
            });
        }
        // Strip surrounding brackets from IPv6 addresses.
        let host = raw_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw_host);

        // Take the path from the original URL string rather than
        // `parsed.path()`. The `url` crate applies WHATWG dot-segment
        // normalization, which silently collapses `.`/`..` path segments and
        // would drop rsync's literal `/./` dot-root pivot used by --relative
        // (-R). The subprocess SSH path passes the operand through verbatim, so
        // the embedded transport must preserve `/./` identically.
        // upstream: flist.c:2874 send_file_list - `strstr(fbuf, "/./")` splits
        // the source arg at the pivot so -R recreates only the components after
        // it; without the literal marker the whole absolute path is recreated.
        let raw_path = raw_url_path(url_str).unwrap_or("");
        if raw_path.is_empty() || raw_path == "/" {
            return Err(SshError::InvalidUrl {
                reason: "empty path".to_owned(),
            });
        }

        // Strip the leading slash that the URL parser always includes.
        let path = &raw_path[1..];

        // Convert ~/... to a home-relative path marker.
        let remote_path = if let Some(rest) = path.strip_prefix("~/") {
            format!("~/{rest}")
        } else if path == "~" {
            "~".to_owned()
        } else {
            format!("/{path}")
        };

        let port = parsed.port().unwrap_or(DEFAULT_PORT);
        let username = {
            let user = parsed.username();
            if user.is_empty() {
                None
            } else {
                Some(user.to_owned())
            }
        };
        let password = parsed.password().map(str::to_owned);

        let mut config = Self {
            host: host.to_owned(),
            port,
            username,
            password,
            ..Self::default()
        };
        // Honor user's ~/.ssh/config Host blocks for the typed alias.
        // URL-supplied fields win over file directives (handled by
        // merge_resolved_host's "only if default" checks below).
        config.apply_ssh_config(host)?;

        Ok((config, remote_path))
    }
}

/// Extracts the literal path component of an `ssh://` URL without dot-segment
/// normalization.
///
/// The path begins at the first `/` after the `scheme://authority` prefix and
/// runs to the query (`?`) or fragment (`#`) delimiter, mirroring how the
/// subprocess SSH transport slices `host:path` operands. Returns `None` when
/// the URL has no path component. Preserving the raw slice keeps rsync's `/./`
/// dot-root pivot intact for `--relative` transfers.
/// Expands one path-valued option in place with the default client token
/// set plus `${ENV}`, leaving a non-UTF-8 path untouched (such a path can
/// only come from an explicit builder call; config-file text is always
/// UTF-8 here).
fn expand_path_option(
    info: &super::token_expand::ConnInfo,
    path: &mut PathBuf,
    option: &str,
) -> Result<(), SshError> {
    let Some(text) = path.to_str() else {
        return Ok(());
    };
    let expanded = super::token_expand::default_client_percent_dollar_expand(text, info, option)?;
    if expanded != text {
        *path = PathBuf::from(expanded);
    }
    Ok(())
}

fn raw_url_path(url_str: &str) -> Option<&str> {
    let after_scheme = &url_str[url_str.find("://")? + 3..];
    let start = after_scheme.find('/')?;
    let path = &after_scheme[start..];
    let end = path.find(['?', '#']).unwrap_or(path.len());
    Some(&path[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use platform::env::EnvGuard;

    #[test]
    fn default_port_is_22() {
        let cfg = SshConfig::default();
        assert_eq!(cfg.port, 22);
    }

    #[test]
    fn default_host_is_empty() {
        let cfg = SshConfig::default();
        assert!(cfg.host.is_empty());
    }

    #[test]
    fn default_username_is_none() {
        let cfg = SshConfig::default();
        assert!(cfg.username.is_none());
    }

    #[test]
    fn default_password_is_none() {
        let cfg = SshConfig::default();
        assert!(cfg.password.is_none());
    }

    #[test]
    fn default_use_agent_is_true() {
        let cfg = SshConfig::default();
        assert!(cfg.use_agent);
    }

    #[test]
    fn default_ciphers_is_none() {
        let cfg = SshConfig::default();
        assert!(cfg.ciphers.is_none());
    }

    #[test]
    fn default_connect_timeout_is_30s() {
        let cfg = SshConfig::default();
        assert_eq!(cfg.connect_timeout, Duration::from_secs(30));
    }

    #[test]
    fn default_keepalive_interval_is_60s() {
        let cfg = SshConfig::default();
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(60)));
    }

    #[test]
    fn default_keepalive_max_count_is_3() {
        let cfg = SshConfig::default();
        assert_eq!(cfg.keepalive_max_count, 3);
    }

    #[test]
    fn default_strict_host_key_checking_is_ask() {
        let cfg = SshConfig::default();
        assert_eq!(cfg.strict_host_key_checking, StrictHostKeyChecking::Ask);
    }

    #[test]
    fn default_ip_preference_is_auto() {
        let cfg = SshConfig::default();
        assert_eq!(cfg.ip_preference, IpPreference::Auto);
    }

    #[test]
    fn default_identity_files_contains_ed25519() {
        let cfg = SshConfig::default();
        assert!(cfg.identity_files.iter().any(|p| p.ends_with("id_ed25519")));
    }

    #[test]
    fn default_identity_files_contains_rsa() {
        let cfg = SshConfig::default();
        assert!(cfg.identity_files.iter().any(|p| p.ends_with("id_rsa")));
    }

    #[test]
    fn default_identity_files_contains_ecdsa() {
        let cfg = SshConfig::default();
        assert!(cfg.identity_files.iter().any(|p| p.ends_with("id_ecdsa")));
    }

    #[test]
    fn default_known_hosts_file_ends_with_known_hosts() {
        let cfg = SshConfig::default();
        if let Some(path) = &cfg.known_hosts_file {
            assert!(path.ends_with("known_hosts"));
        }
    }

    #[test]
    fn builder_host() {
        let mut cfg = SshConfig::default();
        cfg.host("example.com");
        assert_eq!(cfg.host, "example.com");
    }

    #[test]
    fn builder_port() {
        let mut cfg = SshConfig::default();
        cfg.port(2222);
        assert_eq!(cfg.port, 2222);
    }

    #[test]
    fn builder_username() {
        let mut cfg = SshConfig::default();
        cfg.username("alice");
        assert_eq!(cfg.username.as_deref(), Some("alice"));
    }

    #[test]
    fn builder_password() {
        let mut cfg = SshConfig::default();
        cfg.password("secret");
        assert_eq!(cfg.password.as_deref(), Some("secret"));
    }

    #[test]
    fn builder_use_agent() {
        let mut cfg = SshConfig::default();
        cfg.use_agent(false);
        assert!(!cfg.use_agent);
    }

    #[test]
    fn builder_ciphers() {
        let mut cfg = SshConfig::default();
        cfg.ciphers(Some(vec!["aes128-ctr".to_owned()]));
        assert_eq!(cfg.ciphers.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn builder_connect_timeout() {
        let mut cfg = SshConfig::default();
        cfg.connect_timeout(Duration::from_secs(10));
        assert_eq!(cfg.connect_timeout, Duration::from_secs(10));
    }

    #[test]
    fn builder_keepalive_interval_none() {
        let mut cfg = SshConfig::default();
        cfg.keepalive_interval(None);
        assert!(cfg.keepalive_interval.is_none());
    }

    #[test]
    fn builder_keepalive_max_count() {
        let mut cfg = SshConfig::default();
        cfg.keepalive_max_count(5);
        assert_eq!(cfg.keepalive_max_count, 5);
    }

    #[test]
    fn builder_known_hosts_file() {
        let mut cfg = SshConfig::default();
        cfg.known_hosts_file(Some(PathBuf::from("/tmp/known_hosts")));
        assert_eq!(
            cfg.known_hosts_file,
            Some(PathBuf::from("/tmp/known_hosts"))
        );
    }

    #[test]
    fn builder_strict_host_key_checking() {
        let mut cfg = SshConfig::default();
        cfg.strict_host_key_checking(StrictHostKeyChecking::Yes);
        assert_eq!(cfg.strict_host_key_checking, StrictHostKeyChecking::Yes);
    }

    #[test]
    fn builder_ip_preference() {
        let mut cfg = SshConfig::default();
        cfg.ip_preference(IpPreference::ForceV6);
        assert_eq!(cfg.ip_preference, IpPreference::ForceV6);
    }

    #[test]
    fn builder_identity_files() {
        let mut cfg = SshConfig::default();
        cfg.identity_files(vec![PathBuf::from("/tmp/mykey")]);
        assert_eq!(cfg.identity_files, vec![PathBuf::from("/tmp/mykey")]);
    }

    #[test]
    fn builder_chaining() {
        let mut cfg = SshConfig::default();
        cfg.host("example.com").port(2222).username("bob");
        assert_eq!(cfg.host, "example.com");
        assert_eq!(cfg.port, 2222);
        assert_eq!(cfg.username.as_deref(), Some("bob"));
    }

    #[test]
    fn from_url_simple_host_path() {
        let (cfg, path) = SshConfig::from_url("ssh://host/path/to/file").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(cfg.port, 22);
        assert!(cfg.username.is_none());
        assert!(cfg.password.is_none());
        assert_eq!(path, "/path/to/file");
    }

    #[test]
    fn from_url_with_user() {
        let (cfg, path) = SshConfig::from_url("ssh://user@host/path").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(cfg.username.as_deref(), Some("user"));
        assert!(cfg.password.is_none());
        assert_eq!(path, "/path");
    }

    #[test]
    fn from_url_with_user_and_password() {
        let (cfg, path) = SshConfig::from_url("ssh://user:pass@host/path").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(cfg.username.as_deref(), Some("user"));
        assert_eq!(cfg.password.as_deref(), Some("pass"));
        assert_eq!(path, "/path");
    }

    #[test]
    fn from_url_with_port() {
        let (cfg, path) = SshConfig::from_url("ssh://host:2222/path").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(cfg.port, 2222);
        assert_eq!(path, "/path");
    }

    #[test]
    fn from_url_ipv6_bracket() {
        let (cfg, path) = SshConfig::from_url("ssh://user@[::1]:22/path").unwrap();
        assert_eq!(cfg.host, "::1");
        assert_eq!(cfg.port, 22);
        assert_eq!(cfg.username.as_deref(), Some("user"));
        assert_eq!(path, "/path");
    }

    #[test]
    fn from_url_ipv6_no_port() {
        let (cfg, path) = SshConfig::from_url("ssh://[::1]/data").unwrap();
        assert_eq!(cfg.host, "::1");
        assert_eq!(cfg.port, 22);
        assert_eq!(path, "/data");
    }

    #[test]
    fn from_url_home_relative() {
        let (cfg, path) = SshConfig::from_url("ssh://user@host/~/relative/path").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(path, "~/relative/path");
    }

    #[test]
    fn from_url_home_only() {
        let (_cfg, path) = SshConfig::from_url("ssh://host/~").unwrap();
        assert_eq!(path, "~");
    }

    #[test]
    fn from_url_absolute_path() {
        let (_cfg, path) = SshConfig::from_url("ssh://host/absolute/path").unwrap();
        assert_eq!(path, "/absolute/path");
    }

    #[test]
    fn from_url_preserves_dot_root_pivot() {
        // The `/./` dot-root pivot marks where --relative (-R) begins recreating
        // implied dirs. The `url` crate's dot-segment normalization would drop
        // it; the embedded transport must preserve it exactly like the ssh
        // subprocess `host:path` split does.
        let (cfg, path) = SshConfig::from_url("ssh://host/SRC/./a/b/c/").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(path, "/SRC/./a/b/c/");
    }

    #[test]
    fn from_url_preserves_dot_root_pivot_no_trailing_slash() {
        let (_cfg, path) = SshConfig::from_url("ssh://host/SRC/./a/b/c").unwrap();
        assert_eq!(path, "/SRC/./a/b/c");
    }

    #[test]
    fn from_url_dot_root_pivot_with_user_and_port() {
        let (cfg, path) = SshConfig::from_url("ssh://user@host:2222/SRC/./a/b").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(cfg.port, 2222);
        assert_eq!(cfg.username.as_deref(), Some("user"));
        assert_eq!(path, "/SRC/./a/b");
    }

    #[test]
    fn from_url_dot_root_pivot_ipv6() {
        let (cfg, path) = SshConfig::from_url("ssh://[::1]/SRC/./a/b").unwrap();
        assert_eq!(cfg.host, "::1");
        assert_eq!(path, "/SRC/./a/b");
    }

    #[test]
    fn from_url_preserves_home_relative_dot_root_pivot() {
        let (_cfg, path) = SshConfig::from_url("ssh://user@host/~/SRC/./a/b").unwrap();
        assert_eq!(path, "~/SRC/./a/b");
    }

    #[test]
    fn from_url_preserves_trailing_slash() {
        let (_cfg, path) = SshConfig::from_url("ssh://host/data/").unwrap();
        assert_eq!(path, "/data/");
    }

    #[test]
    fn from_url_error_empty_string() {
        let result = SshConfig::from_url("");
        assert!(result.is_err());
    }

    #[test]
    fn from_url_error_non_ssh_scheme() {
        let result = SshConfig::from_url("http://host/path");
        assert!(result.is_err());
        let err = result.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("expected ssh://"), "got: {msg}");
    }

    #[test]
    fn from_url_error_missing_host() {
        let result = SshConfig::from_url("ssh:///path");
        assert!(result.is_err());
    }

    #[test]
    fn from_url_error_empty_path() {
        let result = SshConfig::from_url("ssh://host");
        assert!(result.is_err());
        let err = result.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("empty path"), "got: {msg}");
    }

    #[test]
    fn from_url_error_slash_only_path() {
        let result = SshConfig::from_url("ssh://host/");
        assert!(result.is_err());
        let err = result.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("empty path"), "got: {msg}");
    }

    #[test]
    fn from_url_ipv4_address() {
        let (cfg, path) = SshConfig::from_url("ssh://192.168.1.1/data").unwrap();
        assert_eq!(cfg.host, "192.168.1.1");
        assert_eq!(path, "/data");
    }

    #[test]
    fn from_url_full_featured() {
        let (cfg, path) =
            SshConfig::from_url("ssh://admin:s3cret@server.example.com:2222/~/backups").unwrap();
        assert_eq!(cfg.host, "server.example.com");
        assert_eq!(cfg.port, 2222);
        assert_eq!(cfg.username.as_deref(), Some("admin"));
        assert_eq!(cfg.password.as_deref(), Some("s3cret"));
        assert_eq!(path, "~/backups");
    }

    #[test]
    fn connect_timeout_zero_disables_timeout() {
        let mut cfg = SshConfig::default();
        cfg.connect_timeout(Duration::ZERO);
        assert_eq!(cfg.connect_timeout, Duration::ZERO);
    }

    #[test]
    fn connect_timeout_large_value() {
        let mut cfg = SshConfig::default();
        let one_day = Duration::from_hours(24);
        cfg.connect_timeout(one_day);
        assert_eq!(cfg.connect_timeout, one_day);
    }

    #[test]
    fn keepalive_interval_custom_value() {
        let mut cfg = SshConfig::default();
        cfg.keepalive_interval(Some(Duration::from_secs(15)));
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(15)));
    }

    #[test]
    fn keepalive_interval_sub_second() {
        let mut cfg = SshConfig::default();
        cfg.keepalive_interval(Some(Duration::from_millis(500)));
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_millis(500)));
    }

    #[test]
    fn keepalive_max_count_zero() {
        let mut cfg = SshConfig::default();
        cfg.keepalive_max_count(0);
        assert_eq!(cfg.keepalive_max_count, 0);
    }

    #[test]
    fn keepalive_max_count_large_value() {
        let mut cfg = SshConfig::default();
        cfg.keepalive_max_count(u32::MAX);
        assert_eq!(cfg.keepalive_max_count, u32::MAX);
    }

    #[test]
    fn builder_chaining_timeout_and_keepalive() {
        let mut cfg = SshConfig::default();
        cfg.connect_timeout(Duration::from_secs(5))
            .keepalive_interval(Some(Duration::from_secs(10)))
            .keepalive_max_count(7);
        assert_eq!(cfg.connect_timeout, Duration::from_secs(5));
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(10)));
        assert_eq!(cfg.keepalive_max_count, 7);
    }

    #[test]
    fn builder_disable_keepalive_then_reenable() {
        let mut cfg = SshConfig::default();
        cfg.keepalive_interval(None);
        assert!(cfg.keepalive_interval.is_none());
        cfg.keepalive_interval(Some(Duration::from_secs(30)));
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(30)));
    }

    #[test]
    fn timeout_round_trip_preserves_nanos() {
        let mut cfg = SshConfig::default();
        let precise = Duration::new(10, 123_456_789);
        cfg.connect_timeout(precise);
        assert_eq!(cfg.connect_timeout, precise);
    }

    // Uses `EnvGuard` from the unix-only `platform` crate to isolate
    // HOME/USERPROFILE; the whole test is gated to unix accordingly.
    #[cfg(unix)]
    #[test]
    fn from_url_preserves_defaults_for_non_url_fields() {
        // `from_url` reads the default ssh_config load order, so a
        // top-level directive in the developer's real `~/.ssh/config`
        // (e.g. `ConnectTimeout`) would reach `connect_timeout` now that
        // the pre-`Host` region is honoured. Point HOME/USERPROFILE at an
        // empty directory so the assertion measures URL parsing alone.
        // Safe under nextest's process-per-test isolation (no concurrent
        // env mutation); EnvGuard restores the prior value on drop.
        let home = test_support::create_tempdir();
        let _home = EnvGuard::set("HOME", home.path().as_os_str());
        let _userprofile = EnvGuard::set("USERPROFILE", home.path().as_os_str());

        let (cfg, _) = SshConfig::from_url("ssh://host/path").unwrap();
        let defaults = SshConfig::default();
        assert_eq!(cfg.use_agent, defaults.use_agent);
        assert_eq!(cfg.ciphers, defaults.ciphers);
        assert_eq!(cfg.connect_timeout, defaults.connect_timeout);
        assert_eq!(cfg.keepalive_interval, defaults.keepalive_interval);
        assert_eq!(cfg.keepalive_max_count, defaults.keepalive_max_count);
        assert_eq!(
            cfg.strict_host_key_checking,
            defaults.strict_host_key_checking
        );
        assert_eq!(cfg.ip_preference, defaults.ip_preference);
    }

    #[test]
    fn default_identity_agent_is_none() {
        let cfg = SshConfig::default();
        assert!(cfg.identity_agent.is_none());
    }

    #[test]
    fn builder_identity_agent() {
        let mut cfg = SshConfig::default();
        cfg.identity_agent(Some("/run/agent.sock".to_owned()));
        assert_eq!(cfg.identity_agent.as_deref(), Some("/run/agent.sock"));
    }

    #[test]
    fn identity_agent_from_config_is_applied() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  IdentityAgent /run/custom.sock\n")
            .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.identity_agent.as_deref(), Some("/run/custom.sock"));
    }

    #[test]
    fn proxy_command_from_config_is_applied() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  ProxyCommand ssh -W %h:%p gw\n")
            .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.proxy_command.as_deref(), Some("ssh -W %h:%p gw"));
        assert!(cfg.jump_hosts.is_none());
    }

    #[test]
    fn proxy_jump_and_fdpass_from_config_are_applied() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host example\n  ProxyJump bastion:2222\n  ProxyUseFdpass yes\n",
        )
        .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.jump_hosts.as_deref(), Some("bastion:2222"));
        assert!(cfg.proxy_command.is_none());
        assert!(cfg.proxy_use_fdpass);
    }

    #[test]
    fn host_key_verification_family_from_config_is_applied() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host example\n  \
             UserKnownHostsFile /a/kh /b/kh2\n  \
             GlobalKnownHostsFile /etc/ssh/known\n  \
             HashKnownHosts yes\n  \
             HostKeyAlias alias.internal\n  \
             CheckHostIP yes\n  \
             RevokedHostKeys /etc/ssh/revoked\n",
        )
        .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(
            cfg.user_known_hosts_files,
            Some(vec![PathBuf::from("/a/kh"), PathBuf::from("/b/kh2")])
        );
        assert_eq!(
            cfg.global_known_hosts_files,
            vec![PathBuf::from("/etc/ssh/known")]
        );
        assert!(cfg.hash_known_hosts);
        assert_eq!(cfg.host_key_alias.as_deref(), Some("alias.internal"));
        assert!(cfg.check_host_ip);
        assert_eq!(
            cfg.revoked_host_keys.as_deref(),
            Some(Path::new("/etc/ssh/revoked"))
        );
    }

    #[test]
    fn user_known_hosts_file_none_disables_and_explicit_wins_over_config() {
        // `none` resolves to Some(empty): the user list is explicitly
        // disabled rather than falling back to the default file.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  UserKnownHostsFile none\n").expect("write");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.user_known_hosts_files, Some(Vec::new()));

        // A builder-set value wins over the file (explicit-wins merge).
        let mut cfg2 = SshConfig::default();
        cfg2.user_known_hosts_files(Some(vec![PathBuf::from("/pinned/kh")]));
        cfg2.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(
            cfg2.user_known_hosts_files,
            Some(vec![PathBuf::from("/pinned/kh")])
        );
    }

    #[test]
    fn verification_family_defaults_when_unconfigured() {
        // Non-vacuity: a config that mentions none of the family leaves every
        // slot at its default, so the assertions above track real reads.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  User someone\n").expect("write");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert!(cfg.user_known_hosts_files.is_none());
        assert!(cfg.global_known_hosts_files.is_empty());
        assert!(!cfg.hash_known_hosts);
        assert!(cfg.host_key_alias.is_none());
        assert!(!cfg.check_host_ip);
        assert!(cfg.revoked_host_keys.is_none());
    }

    /// Non-vacuity control: with no proxy directives the config keeps its
    /// direct-dial defaults, so the merge above is filling from the file
    /// rather than setting these fields unconditionally.
    #[test]
    fn proxy_fields_default_to_direct_dial() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  Port 2200\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert!(cfg.proxy_command.is_none());
        assert!(cfg.jump_hosts.is_none());
        assert!(!cfg.proxy_use_fdpass);
    }

    #[test]
    fn identities_only_sets_the_flag_and_keeps_the_identity_list() {
        // `IdentitiesOnly` selects which keys may be offered; it is not an
        // instruction to forget the configured identities. Discarding them
        // would leave nothing for the agent restriction to match against.
        // upstream: openssh/sshconnect2.c:1753.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host example\n  IdentitiesOnly yes\n  IdentityFile /keys/deploy\n",
        )
        .expect("write config");

        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");

        assert!(cfg.identities_only);
        assert_eq!(cfg.identity_files, vec![PathBuf::from("/keys/deploy")]);
    }

    #[test]
    fn identities_only_alone_keeps_the_built_in_default_identities() {
        // A bare `IdentitiesOnly yes` configures no identity, so the built-in
        // `~/.ssh/id_*` defaults stand and remain offerable - upstream adds
        // them in fill_default_options regardless of the flag
        // (openssh/readconf.c:2860). Emptying the list here would turn the
        // directive into "offer nothing at all".
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  IdentitiesOnly yes\n").expect("write config");

        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");

        assert!(cfg.identities_only);
        // Non-vacuity: with no home directory both sides would be empty and
        // the comparison could not tell a preserved list from a cleared one.
        assert!(
            !cfg.identity_files.is_empty(),
            "no home directory, so this cell cannot distinguish preserved from cleared",
        );
        assert_eq!(cfg.identity_files, default_identity_files());
    }

    #[test]
    fn configured_identity_file_replaces_the_built_in_defaults() {
        // upstream: openssh/readconf.c:2860 seeds `~/.ssh/id_*` only when no
        // `IdentityFile` was configured, so a configured identity replaces the
        // defaults rather than queueing behind them.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  IdentityFile /keys/deploy\n").expect("write config");

        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");

        assert_eq!(cfg.identity_files, vec![PathBuf::from("/keys/deploy")]);
    }

    #[test]
    fn identities_only_defaults_to_off() {
        // upstream: openssh/readconf.c:2905 leaves the flag off unless set.
        assert!(!SshConfig::default().identities_only);
    }

    #[test]
    fn connect_timeout_from_config_reaches_the_connect_field() {
        // The behavioural pin for the config -> connector plumbing: the
        // directive lands in `SshConfig::connect_timeout`, the exact field
        // the russh connect site wraps the TCP dial with. Unit-level on
        // the plumbing; the dial itself is exercised by the connect tests.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  ConnectTimeout 7\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.connect_timeout, Duration::from_secs(7));
    }

    #[test]
    fn explicit_connect_timeout_wins_over_config() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  ConnectTimeout 7\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.connect_timeout(Duration::from_secs(3));
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.connect_timeout, Duration::from_secs(3));
    }

    #[test]
    fn connect_timeout_under_a_non_matching_host_keeps_the_default() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host other\n  ConnectTimeout 7\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.connect_timeout, SshConfig::default().connect_timeout);
    }

    #[test]
    fn address_family_reaches_the_ip_preference_knob() {
        // The effect pin: an `AddressFamily` directive lands in
        // `SshConfig::ip_preference`, the field `embedded::resolve` filters
        // DNS answers by.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  AddressFamily inet6\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.ip_preference, IpPreference::ForceV6);
    }

    #[test]
    fn address_family_inet_forces_v4() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  AddressFamily inet\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.ip_preference, IpPreference::ForceV4);
    }

    #[test]
    fn explicit_ip_preference_wins_over_config() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  AddressFamily inet\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.ip_preference(IpPreference::ForceV6);
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.ip_preference, IpPreference::ForceV6);
    }

    #[test]
    fn server_alive_interval_reaches_the_keepalive_knob() {
        // The effect pin: `ServerAliveInterval` lands in
        // `SshConfig::keepalive_interval`, which `embedded::connect`
        // forwards into the russh client config.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  ServerAliveInterval 15\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(15)));
    }

    #[test]
    fn server_alive_interval_zero_disables_keepalives() {
        // Upstream stores 0 = disabled (openssh/readconf.c:1916); the
        // transport models "off" as `None`.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  ServerAliveInterval 0\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.keepalive_interval, None);
    }

    /// The algorithm lists and `RekeyLimit` reach the fields the connect
    /// path composes from, and a value set before the load is kept.
    #[test]
    fn algorithm_lists_and_rekeylimit_reach_the_transport_fields() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host example\n  Ciphers +aes128-cbc\n  MACs -hmac-sha1\n  \
             KexAlgorithms ^curve25519-sha256\n  HostKeyAlgorithms ssh-ed25519*\n  \
             RekeyLimit 1M 30\n",
        )
        .expect("write config");
        let mut cfg = SshConfig {
            mac_spec: Some("hmac-sha2-256".to_owned()),
            ..SshConfig::default()
        };
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.cipher_spec.as_deref(), Some("+aes128-cbc"));
        assert_eq!(cfg.mac_spec.as_deref(), Some("hmac-sha2-256"));
        assert_eq!(cfg.kex_spec.as_deref(), Some("^curve25519-sha256"));
        assert_eq!(cfg.host_key_spec.as_deref(), Some("ssh-ed25519*"));
        assert_eq!(cfg.rekey_limit, Some(1 << 20));
        assert_eq!(cfg.rekey_interval, Some(30));
    }

    #[test]
    fn server_alive_count_max_reaches_the_keepalive_knob() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  ServerAliveCountMax 7\n").expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.keepalive_max_count, 7);
    }

    #[test]
    fn server_alive_interval_first_obtained_wins() {
        // Two directives in the same block: the FIRST claims the slot.
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host example\n  ServerAliveInterval 15\n  ServerAliveInterval 99\n",
        )
        .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(15)));
    }

    #[test]
    fn connection_establishment_options_under_non_matching_host_keep_defaults() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host other\n  AddressFamily inet6\n  ServerAliveInterval 15\n  ServerAliveCountMax 7\n",
        )
        .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        let default = SshConfig::default();
        assert_eq!(cfg.ip_preference, default.ip_preference);
        assert_eq!(cfg.keepalive_interval, default.keepalive_interval);
        assert_eq!(cfg.keepalive_max_count, default.keepalive_max_count);
    }

    #[test]
    fn bad_server_alive_count_max_is_refused() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  ServerAliveCountMax bogus\n").expect("write config");
        let mut cfg = SshConfig::default();
        let err = cfg
            .apply_ssh_config_from(&path, "example")
            .expect_err("bad integer must be refused");
        assert!(
            err.to_string().contains("integer value invalid."),
            "got {err}"
        );
    }

    #[test]
    fn bad_address_family_is_refused() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  AddressFamily ipv4\n").expect("write config");
        let mut cfg = SshConfig::default();
        let err = cfg
            .apply_ssh_config_from(&path, "example")
            .expect_err("bad address family must be refused");
        assert!(
            err.to_string().contains("unsupported option \"ipv4\"."),
            "got {err}"
        );
    }

    #[test]
    fn explicit_identity_agent_wins_over_config() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  IdentityAgent /run/from-file.sock\n")
            .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.identity_agent(Some("/run/explicit.sock".to_owned()));
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(cfg.identity_agent.as_deref(), Some("/run/explicit.sock"));
    }

    // The per-option token applicability table, pinned through the live
    // apply path. Upstream expands the path-valued options at USE time
    // with the FINAL connection parameters (openssh/ssh.c:1459-1526,
    // :2369-2370), which is why `%h` below resolves to the `Hostname`
    // rewrite and `%p` to the `Port` directive, not to the typed alias
    // and default port.

    #[test]
    fn identity_file_expands_tokens_against_final_parameters() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host example\n  Hostname real.example.com\n  Port 2222\n  IdentityFile /k/%h_%p_%n\n",
        )
        .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert!(
            cfg.identity_files
                .contains(&PathBuf::from("/k/real.example.com_2222_example")),
            "got {:?}",
            cfg.identity_files
        );
        assert_eq!(cfg.host_alias.as_deref(), Some("example"));
    }

    #[test]
    fn known_hosts_and_revoked_keys_expand_tokens() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host example\n  UserKnownHostsFile /kh/%n.known\n  RevokedHostKeys /rk/%n.rev\n",
        )
        .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(
            cfg.user_known_hosts_files,
            Some(vec![PathBuf::from("/kh/example.known")])
        );
        assert_eq!(
            cfg.revoked_host_keys,
            Some(PathBuf::from("/rk/example.rev"))
        );
    }

    /// `GlobalKnownHostsFile` deliberately keeps a `%` literal: upstream
    /// only tilde-expands that option (openssh/ssh.c:1751
    /// `tilde_expand_paths`), so expanding it here would diverge.
    #[test]
    fn global_known_hosts_keeps_percent_literal() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  GlobalKnownHostsFile /g/%n.known\n")
            .expect("write config");
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(
            cfg.global_known_hosts_files,
            vec![PathBuf::from("/g/%n.known")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn identity_agent_expands_env_and_tokens() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "Host example\n  IdentityAgent /run/${OC_T1210_AGENT_DIR}/%n.sock\n",
        )
        .expect("write config");
        let _var = EnvGuard::set("OC_T1210_AGENT_DIR", std::ffi::OsStr::new("agents"));
        let mut cfg = SshConfig::default();
        cfg.apply_ssh_config_from(&path, "example")
            .expect("config accepted");
        assert_eq!(
            cfg.identity_agent.as_deref(),
            Some("/run/agents/example.sock")
        );
    }

    /// An unknown `%` key in an expanded option aborts the load with
    /// upstream's wording (openssh/misc.c:1345-1363 `unknown key`).
    #[test]
    fn unknown_token_in_identity_file_is_refused() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host example\n  IdentityFile /k/%q\n").expect("write config");
        let mut cfg = SshConfig::default();
        let err = cfg
            .apply_ssh_config_from(&path, "example")
            .expect_err("unknown token must refuse the load");
        assert!(err.to_string().contains("unknown key %q"), "got {err}");
    }
}
