use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use metadata::id_lookup::UserGroupsError;

use super::{AuthUser, MaxConnections};
// HostPattern is defined in the parent daemon module (via include!() of config_helpers.rs).
use crate::daemon::HostPattern;
use crate::daemon::peer_address::PeerAddress;

/// Resolved `gid` directive for a daemon module's privilege drop.
///
/// upstream: clientserver.c:848-879 `rsync_module()` parses `lp_gid()` as a
/// whitespace/comma-separated list via `conf_strtok`. A leading `*` requests
/// all groups the target user belongs to (`want_all_groups()`, called at
/// clientserver.c:849); any remaining tokens are explicit groups added with
/// `add_a_group`. The first concrete gid becomes the process primary group via
/// `setgid` (clientserver.c:1098), and the whole list is installed with
/// `setgroups` (clientserver.c:1105), clearing inherited supplementary groups.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum GidSetting {
    /// An explicit, non-empty list of numeric gids. The first entry is the
    /// primary group.
    List(Vec<u32>),
    /// `gid = *` - every group of the target uid, followed by `extra` explicit
    /// gids listed after the `*`.
    AllUserGroups {
        /// Explicit gids that follow the leading `*` token.
        extra: Vec<u32>,
    },
}

/// A `uid` or `gid` value that did not resolve when the config was loaded.
///
/// upstream: loadparm.c stores the value verbatim and rsync_module()
/// resolves it only when a client selects the module (clientserver.c:833-875),
/// so the failure refuses that one module with `@ERROR: invalid uid` /
/// `@ERROR: invalid gid` instead of stopping the daemon. For `gid` the value is
/// the first token add_a_group() rejects - a name that does not resolve, or a
/// `*` that is not the first entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum UnresolvedId {
    /// The module's `uid` value.
    Uid(String),
    /// The rejected `gid` token.
    Gid(String),
}

/// Configuration for a single rsync module.
///
/// A module represents a named filesystem path that can be accessed via rsync daemon.
/// Each module has its own access controls and metadata handling options.
///
/// upstream: loadparm.c - each `[module]` section in `rsyncd.conf` produces one
/// set of parameters accessible via `lp_*()` functions. daemon-parm.txt defines
/// the parameter table with types, defaults, and scope (Globals vs Locals); the
/// build generates daemon-parm.h from it.
/// The string parameters oc parses into typed fields while loading the config.
///
/// Upstream keeps every `STRING` parameter as text and expands its `%VAR%`
/// references on the first read (loadparm.c:330 `RETURN_EXPANDED`), which for
/// these is when a client selects the module. A value holding a reference
/// therefore cannot be parsed at load time: it waits in [`DeferredTemplates`]
/// and is parsed once the connection variables it may name are known.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeferredParam {
    /// `hosts allow`, read by `allow_access()` (access.c:347).
    HostsAllow,
    /// `hosts deny`, read by `allow_access()` (access.c:348).
    HostsDeny,
    /// `auth users`, read by `auth_server()` (authenticate.c:286).
    AuthUsers,
    /// `uid`, read at clientserver.c:837.
    Uid,
    /// `gid`, read at clientserver.c:848.
    Gid,
    /// `refuse options`, read by `set_refuse_options()` (options.c:1037).
    RefuseOptions,
}

impl DeferredParam {
    /// Number of deferred parameters; sizes the per-parameter slot arrays.
    pub(crate) const COUNT: usize = 6;

    /// Maps a normalized config key to its deferred parameter.
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Some(match key {
            "hostsallow" => Self::HostsAllow,
            "hostsdeny" => Self::HostsDeny,
            "authusers" => Self::AuthUsers,
            "uid" => Self::Uid,
            "gid" => Self::Gid,
            "refuseoptions" => Self::RefuseOptions,
            _ => return None,
        })
    }
}

/// Unexpanded values of the [`DeferredParam`]s a module still has to parse.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DeferredTemplates([Option<String>; DeferredParam::COUNT]);

impl DeferredTemplates {
    /// Wraps one optional template per [`DeferredParam`], in declaration order.
    pub(crate) const fn new(templates: [Option<String>; DeferredParam::COUNT]) -> Self {
        Self(templates)
    }

    /// Removes and returns the template waiting for `param`, so each value is
    /// expanded exactly once, like upstream's `_EXP` flag.
    pub(crate) fn take(&mut self, param: DeferredParam) -> Option<String> {
        self.0[param as usize].take()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ModuleDefinition {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) comment: Option<String>,
    pub(crate) hosts_allow: Vec<HostPattern>,
    pub(crate) hosts_deny: Vec<HostPattern>,
    pub(crate) auth_users: Vec<AuthUser>,
    /// Minimum daemon-auth digest this module accepts, as written by the
    /// operator. `None` (the default) imposes no floor.
    ///
    /// Kept as the raw configured string rather than a resolved digest so an
    /// unsupported name fails the way upstream fails it: the daemon still
    /// starts and every other module keeps serving, while a connection to
    /// *this* module is refused (authenticate.c:313-322 `auth_server()`).
    /// Resolving at parse time would turn one module's typo into a daemon that
    /// will not start.
    ///
    /// upstream: daemon-parm.txt:19 `STRING auth_digest NULL` (a Locals entry).
    pub(crate) auth_digest: Option<String>,
    pub(crate) secrets_file: Option<PathBuf>,
    pub(crate) refuse_options: Vec<String>,
    pub(crate) read_only: bool,
    pub(crate) write_only: bool,
    /// Tri-state `numeric ids` directive (upstream BOOL3): `None` = unset,
    /// `Some(true)` = yes, `Some(false)` = no. The unset third state is
    /// load-bearing: under chroot, upstream (clientserver.c:1292-1295) treats
    /// an unset value as enabled because there is no `/etc/passwd` inside the
    /// chroot for name<->id resolution. Collapsing it to `false` would make a
    /// default-config chrooted module wrongly perform name-based id mapping.
    pub(crate) numeric_ids: Option<bool>,
    pub(crate) uid: Option<u32>,
    pub(crate) gid: Option<GidSetting>,
    /// A `uid`/`gid` that failed to resolve at load; refused when selected.
    pub(crate) unresolved_id: Option<UnresolvedId>,
    pub(crate) timeout: Option<NonZeroU64>,
    pub(crate) listable: bool,
    pub(crate) use_chroot: bool,
    /// Whether `use chroot` was set explicitly (module or global section), as
    /// opposed to defaulting.
    ///
    /// upstream tracks this as the tri-state `use_chroot < 0` (unset). When
    /// unset and the runtime `chroot()` probe fails (the rootless-daemon case)
    /// the daemon falls back to no-chroot with a notice instead of refusing the
    /// connection.
    ///
    /// upstream: clientserver.c:887-900 `rsync_module()`.
    pub(crate) use_chroot_explicit: bool,
    pub(crate) max_connections: MaxConnections,
    pub(crate) incoming_chmod: Option<String>,
    pub(crate) outgoing_chmod: Option<String>,
    /// When true, stores privileged metadata (uid/gid, devices) in xattrs instead of applying.
    ///
    /// This mirrors upstream rsync's `fake super` directive from `rsyncd.conf(5)`.
    /// Enables backup/restore operations without root privileges by storing ownership
    /// and special file metadata in the `user.rsync.%stat` extended attribute.
    pub(crate) fake_super: bool,
    /// Whether this module opts out of the operator-path symlink confinement.
    ///
    /// upstream: `daemon-parm.txt:60` - `BOOL insecure_links False`, a Locals
    /// entry. Read only through `lp_insecure_links(module_id)` inside
    /// `symlink_optout_allowed()` (`syscall.c:139`); a peer-supplied
    /// `--insecure-links` can never reach it, which is why the daemon and local
    /// opt-outs are distinct types in `fast_io::confinement`.
    pub(crate) insecure_links: bool,
    /// Whether this module's sender may use the parallel delta scan.
    ///
    /// oc-only (`parallel delta scan`, no upstream counterpart): the server-side
    /// switch for `--parallel-delta-scan` on pulls. The client never forwards
    /// that flag, because an upstream server rejects unknown options, so the
    /// daemon decides for its own sender. Nothing goes on the wire, and the
    /// scan's output stays upstream-compatible. Inert when the module receives.
    pub(crate) parallel_delta_scan: bool,
    /// Controls whether symlink targets are munged with a `/rsyncd-munged/` prefix.
    ///
    /// When `None`, the effective value defaults to `!use_chroot` (upstream behaviour).
    /// When `Some(true)`, munging is always enabled. When `Some(false)`, munging is
    /// always disabled regardless of chroot setting.
    ///
    /// upstream: clientserver.c:1074-1075 `rsync_module()` - an unset value
    /// becomes `!use_chroot || module_dirlen`, i.e. true when `use chroot` is off
    /// or the module path has a non-empty inner path after a `/./` split.
    pub(crate) munge_symlinks: Option<bool>,
    /// Upstream's `sanitize_paths` for this module, pinned from the configured
    /// path before the chroot rewrite replaces it. `None` derives it; see
    /// [`sanitize_paths`](Self::sanitize_paths).
    pub(crate) pinned_sanitize_paths: Option<bool>,
    /// Caps the client's requested verbosity level.
    ///
    /// upstream: daemon-parm.txt:51 `INTEGER max_verbosity 1`.
    pub(crate) max_verbosity: i32,
    /// When true, I/O errors during delete operations are ignored.
    ///
    /// upstream: daemon-parm.txt:58 `BOOL ignore_errors False`.
    pub(crate) ignore_errors: bool,
    /// When true, files the daemon cannot read are silently skipped.
    ///
    /// upstream: daemon-parm.txt:59 `BOOL ignore_nonreadable False`.
    pub(crate) ignore_nonreadable: bool,
    /// When true, per-file transfer logging is enabled.
    ///
    /// upstream: daemon-parm.txt:65 `BOOL transfer_logging False`.
    pub(crate) transfer_logging: bool,
    /// Format string for per-file transfer log entries.
    ///
    /// upstream: daemon-parm.txt:36 `STRING log_format "%o %h [%a] %m (%u) %f %l"`.
    pub(crate) log_format: Option<String>,
    /// Per-module log file path.
    ///
    /// upstream: daemon-parm.txt:35 `STRING log_file NULL` (a Locals entry).
    pub(crate) log_file: Option<PathBuf>,
    /// Glob patterns of files that should not be compressed during transfer.
    ///
    /// upstream: daemon-parm.txt:23 `STRING dont_compress DEFAULT_DONT_COMPRESS`.
    pub(crate) dont_compress: Option<String>,
    /// Command to execute early in the connection, before file list exchange.
    ///
    /// upstream: daemon-parm.txt:24 `STRING early_exec NULL`; `rsync_module()`
    /// starts it at clientserver.c:996, after authentication and before the
    /// client's arguments are read.
    pub(crate) early_exec: Option<String>,
    /// Command to execute before a transfer begins.
    ///
    /// upstream: daemon-parm.txt:41 `STRING pre-xfer_exec NULL`.
    pub(crate) pre_xfer_exec: Option<String>,
    /// Command to execute after a transfer completes.
    ///
    /// upstream: daemon-parm.txt:40 `STRING post-xfer_exec NULL`.
    pub(crate) post_xfer_exec: Option<String>,
    /// External program for mapping user/group names to IDs and vice versa.
    ///
    /// Used when the daemon runs in a chroot where `/etc/passwd` is unavailable.
    /// upstream: daemon-parm.txt:38 `STRING name_converter NULL`.
    pub(crate) name_converter: Option<String>,
    /// Temporary directory for receiving files before final placement.
    ///
    /// upstream: daemon-parm.txt:48 `PATH temp_dir NULL`.
    pub(crate) temp_dir: Option<String>,
    /// Character set for filename conversion.
    ///
    /// upstream: daemon-parm.txt:21 `STRING charset NULL`.
    pub(crate) charset: Option<String>,
    /// When true, DNS forward lookup verification is performed on connecting hosts.
    ///
    /// upstream: daemon-parm.txt:57 `BOOL forward_lookup True`.
    pub(crate) forward_lookup: bool,
    /// When true, the daemon checks that the secrets file has appropriate permissions.
    ///
    /// upstream: daemon-parm.txt:64 `BOOL strict_modes True`.
    /// Controls whether the secrets file must not be world-readable.
    pub(crate) strict_modes: bool,
    /// When true, the module asks for the PAM account check after a login.
    ///
    /// This daemon has no PAM support, so it refuses every client of such a
    /// module instead of serving it without the check.
    ///
    /// upstream: rsync 3.5.3 daemon-parm.txt `BOOL use_pam False`.
    pub(crate) use_pam: bool,
    /// Path to a file containing exclude patterns for this module.
    ///
    /// upstream: daemon-parm.txt:26 `STRING exclude_from NULL`; loaded via
    /// `parse_filter_file()` in `rsync_module()` (clientserver.c:946-948).
    pub(crate) exclude_from: Option<PathBuf>,
    /// Path to a file containing include patterns for this module.
    ///
    /// upstream: daemon-parm.txt:32 `STRING include_from NULL`; loaded via
    /// `parse_filter_file()` in `rsync_module()` (clientserver.c:937-939).
    pub(crate) include_from: Option<PathBuf>,
    /// Direct filter rules for this module (space-separated, repeatable).
    ///
    /// upstream: daemon-parm.txt:27 `STRING filter NULL`; parsed with
    /// `FILTRULE_WORD_SPLIT` in `rsync_module()` (clientserver.c:933-935).
    pub(crate) filter: Vec<String>,
    /// Direct exclude rules for this module (space-separated, repeatable).
    ///
    /// upstream: daemon-parm.txt:25 `STRING exclude NULL`; parsed with
    /// `FILTRULE_WORD_SPLIT` in `rsync_module()` (clientserver.c:950-952).
    pub(crate) exclude: Vec<String>,
    /// Direct include rules for this module (space-separated, repeatable).
    ///
    /// upstream: daemon-parm.txt:31 `STRING include NULL`; parsed with
    /// `FILTRULE_INCLUDE | FILTRULE_WORD_SPLIT` in `rsync_module()`
    /// (clientserver.c:941-944).
    pub(crate) include: Vec<String>,
    /// Whether the daemon opens source files with `O_NOATIME`: `None` keeps the
    /// client's `--open-noatime` / `--no-open-noatime` choice, `Some(v)`
    /// replaces it with `v`.
    ///
    /// Only effective on Linux where `O_NOATIME` is supported; elsewhere it is
    /// accepted and has no effect.
    ///
    /// upstream: daemon-parm.txt:70 `BOOL3 open_noatime Unset`; clientserver.c:1176-1177
    /// overrides the client's choice whenever the value is set, including to no.
    pub(crate) open_noatime: Option<bool>,
    /// Daemon-wide zero-copy policy for this module's socket sends.
    ///
    /// oc-only, not an rsyncd.conf directive: it comes from the daemon's own
    /// `--zero-copy` / `--no-zero-copy` flag or `OC_RSYNC_ZERO_COPY`, resolved
    /// once at startup and stamped onto every module. Never taken from the
    /// client, which keeps zero-copy a local decision on each node.
    pub(crate) zero_copy_policy: fast_io::ZeroCopyPolicy,
    /// Whether reverse DNS lookups are enabled for this module (default: true).
    ///
    /// Inherits the global-section value when the module does not override it.
    /// upstream: daemon-parm.txt:63 `BOOL reverse_lookup True`; consumed
    /// per-module at clientserver.c:768 `lp_reverse_lookup(i)`.
    pub(crate) reverse_lookup: bool,
    /// Per-module lock file override for cross-process max-connections counting.
    ///
    /// `None` inherits the daemon-wide lock file. upstream: daemon-parm.txt:34
    /// `STRING lock_file DEFAULT_LOCK_FILE`; consumed per-module at clientserver.c:791
    /// `claim_connection(lp_lock_file(i), lp_max_connections(i))`.
    pub(crate) lock_file: Option<PathBuf>,
    /// Per-module syslog ident (tag) override, resolved with the global default.
    ///
    /// `None` means the module did not set (and no global `syslog tag` directive
    /// supplied) a value, so it inherits the daemon-global tag opened at startup.
    /// upstream: daemon-parm.txt:44 `STRING syslog_tag "rsyncd"`; consumed
    /// per-module at log.c:152 `openlog(lp_syslog_tag(module_id), ...)`.
    pub(crate) syslog_tag: Option<String>,
    /// Per-module syslog facility name override, resolved with the global
    /// default (canonical lowercase, e.g. "daemon", "local3").
    ///
    /// `None` means the module inherits the daemon-global facility. upstream:
    /// daemon-parm.txt:54 `ENUM syslog_facility LOG_DAEMON`; consumed per-module
    /// at log.c:152 `openlog(..., lp_syslog_facility(module_id))`.
    pub(crate) syslog_facility: Option<String>,
    /// Values of typed parameters that hold a `%VAR%` reference and are parsed
    /// when a client selects the module.
    pub(crate) deferred: DeferredTemplates,
}

impl ModuleDefinition {
    /// Checks whether a peer is permitted to access this module.
    ///
    /// Mirrors upstream `access.c:allow_access()`:
    ///
    /// 1. If `hosts allow` is non-empty and the peer matches any allow
    ///    pattern, access is granted - the deny list is not consulted.
    /// 2. If `hosts allow` is non-empty and the peer matches no allow
    ///    pattern and `hosts deny` is empty, access is refused.
    /// 3. Otherwise the deny list is consulted. If the peer matches any
    ///    deny pattern, access is refused. Otherwise access is granted.
    ///
    /// Deviation from upstream (GHSA-rjfm-3w2m-jf4f): when the peer's
    /// hostname is unresolved (a `PeerHost::Sentinel`) and ANY `hosts deny`
    /// rule is hostname-based, the deny check fails closed. Upstream relies on
    /// reverse DNS being available at access-check time (it performs the
    /// lookup before its per-connection `daemon chroot` so the result is
    /// cached); oc-rsync applies `daemon chroot` once at startup, before the
    /// accept loop, so per-peer DNS can fail post-chroot when the chroot lacks
    /// NSS configuration. The guard sits on the deny
    /// branch only - if the peer already matched a `hosts allow` rule we
    /// admit them regardless of DNS state, matching upstream's "allow
    /// short-circuits deny" semantics.
    ///
    /// upstream: access.c:357-363 `allow_access()` - "If we match an allow-list
    /// item, we always allow access." Allow-list match returns 1
    /// unconditionally; the deny list is consulted only when the allow
    /// list either is absent or did not match.
    /// upstream: clientserver.c:1458-1478 `start_daemon()` - reverse DNS
    /// before chroot ensures `client_name()` returns a real hostname when
    /// ACLs are evaluated.
    ///
    /// A peer whose address text this platform cannot read has no address; see
    /// `unresolved_peer_matches_address_token` for how it meets address tokens.
    pub(crate) fn permits_peer(&self, peer: &PeerAddress, host: super::PeerHost<'_>) -> bool {
        // upstream: access.c:357-363 - allow-list short-circuit. A peer
        // matching any allow pattern is admitted before the deny list is
        // consulted; a peer matching nothing in a non-empty allow list is
        // refused only when there is no deny list to fall through to.
        if !self.hosts_allow.is_empty() {
            if self
                .hosts_allow
                .iter()
                .any(|pattern| self.host_matches(pattern, peer, host, false))
            {
                return true;
            }
            if self.hosts_deny.is_empty() {
                return false;
            }
        }

        // GHSA-rjfm-3w2m-jf4f: fail closed when hostname resolution produced
        // no name and any deny rule is hostname-based. Without this guard, a
        // peer whose reverse DNS returns no name (e.g., because the daemon's
        // chroot lacks `/etc/resolv.conf` and the NSS shared objects)
        // silently bypasses hostname-pattern deny rules. This guard only
        // fires on the deny path - the allow short-circuit above lets a
        // matched peer through without depending on hostname state, which is
        // what keeps `hosts allow = UNKNOWN` usable.
        //
        // Keyed on the SENTINEL, not on the string being absent: the host is
        // now always a matchable name, so the variant is the only thing that
        // still distinguishes "DNS gave us this" from "nobody could".
        //
        // Matched EXHAUSTIVELY rather than through a boolean helper. "sentinel
        // iff no name was resolved" is a biconditional over today's two
        // variants and would silently become false if a third were added - a
        // resolved-but-empty name, say - defaulting the new state into
        // "allowed". With the match, adding a variant is a compile error here,
        // so the decision has to be made rather than inherited. This is the one
        // line in the module where being wrong is a security regression rather
        // than a parity one.
        let name_was_resolved = match host {
            super::PeerHost::Resolved(_) => true,
            super::PeerHost::Sentinel(_) => false,
        };
        if !name_was_resolved
            && self
                .hosts_deny
                .iter()
                .any(super::super::HostPattern::requires_hostname)
        {
            return false;
        }

        if self
            .hosts_deny
            .iter()
            .any(|pattern| self.host_matches(pattern, peer, host, true))
        {
            return false;
        }

        true
    }

    /// Returns whether `pattern` matches the connecting peer, combining the
    /// reverse-DNS name-pattern match with forward-DNS resolution of the
    /// rule's hostname token.
    ///
    /// upstream: access.c:335 `match_hostname(host_ptr, addr, tok, deny) ||
    /// match_address(addr, tok)` - a peer matches a `hosts allow`/`hosts deny`
    /// token when its reverse-DNS name matches the token pattern OR the token
    /// forward-resolves to the peer's address. Forward resolution is gated on
    /// the module's `forward lookup` parameter (access.c:60 `allow_forward_dns`).
    ///
    /// `deny` names which list is being scanned. Upstream threads it as a
    /// per-call flag through `access_match` - 0 for the allow list
    /// (access.c:295), 1 for the deny list (access.c:304) - and the ONE place
    /// it is read is the unresolvable-token branch (access.c:68-74). It is a
    /// parameter rather than module state for the same reason it is upstream:
    /// one rule, read differently per call.
    fn host_matches(
        &self,
        pattern: &HostPattern,
        peer: &PeerAddress,
        host: super::PeerHost<'_>,
        deny: bool,
    ) -> bool {
        pattern.matches_peer(peer.ip(), host.as_str(), deny)
            || pattern.forward_resolve_matches(peer, self.forward_lookup, deny)
    }

    /// [`Self::permits_peer`] for a peer connecting from `addr` with no scope.
    #[cfg(test)]
    pub(crate) fn permits(&self, addr: std::net::IpAddr, host: super::PeerHost<'_>) -> bool {
        self.permits_peer(
            &PeerAddress::from_socket(std::net::SocketAddr::new(addr, 0)),
            host,
        )
    }

    /// Returns whether any host pattern requires DNS hostname resolution.
    pub(in crate::daemon) fn requires_hostname_lookup(&self) -> bool {
        self.hosts_allow
            .iter()
            .chain(self.hosts_deny.iter())
            .any(HostPattern::requires_hostname)
    }

    /// Returns whether this module requires user authentication.
    pub(in crate::daemon) fn requires_authentication(&self) -> bool {
        !self.auth_users.is_empty()
    }

    /// Returns the authorizing match if the username is authorized for this
    /// module, including the concrete group name for an `@group` match.
    ///
    /// Delegates to `authorize_auth_user`, which evaluates `auth users`
    /// tokens in configuration order (wildcard match for plain tokens; wildcard
    /// match against the user's own groups for `@group` tokens), first match
    /// wins.
    ///
    /// # Errors
    ///
    /// When an `@group` token is reached and the user's groups cannot be used.
    ///
    /// upstream: authenticate.c:351-402 `auth_server()`.
    pub(crate) fn get_auth_user(
        &self,
        username: &str,
    ) -> Result<Option<super::AuthMatch<'_>>, UserGroupsError> {
        super::authorize_auth_user(&self.auth_users, username, &super::SystemGroupMembership)
    }

    /// Returns the configured `max connections` setting.
    pub(crate) const fn max_connections(&self) -> MaxConnections {
        self.max_connections
    }

    /// Inherits refuse options from the global config if none are set locally.
    pub(in crate::daemon) fn inherit_refuse_options(&mut self, options: &[String]) {
        if self.refuse_options.is_empty() {
            self.refuse_options = options.to_vec();
        }
    }

    /// Applies the daemon's `--log-file-format` to this module.
    ///
    /// upstream: options.c:890 stores the command-line value in the
    /// `logfile_format` global, and clientserver.c:823-824 falls back to the
    /// module's `log format` only while that global is still NULL - so the
    /// command-line format replaces the module's and logs per file even when
    /// the module leaves `transfer logging` off.
    pub(in crate::daemon) fn apply_log_file_format(&mut self, format: &str) {
        self.transfer_logging = true;
        self.log_format = Some(format.to_owned());
    }

    /// Returns whether symlink munging is effective for this module.
    ///
    /// An explicit `munge symlinks` directive always wins. When unset (auto),
    /// upstream defaults munging on whenever the module is not fully chrooted -
    /// either because `use chroot` is off, or because a partial-chroot module
    /// path splits at a `/./` marker (`module_dirlen > 0`), which still exposes
    /// a sanitized inner path.
    ///
    /// upstream: clientserver.c:1074-1075 -
    /// `munge_symlinks = !use_chroot || module_dirlen`.
    #[allow(dead_code)] // Wired during file list send/receive in daemon mode
    pub(crate) fn effective_munge_symlinks(&self) -> bool {
        self.munge_symlinks
            .unwrap_or(!self.use_chroot || self.has_inside_chroot_split())
    }

    /// Returns whether a transfer in this module runs with upstream's
    /// `sanitize_paths`, which sanitizes received symlink targets when munging
    /// is off.
    ///
    /// upstream: clientserver.c:1071-1072 - `if (module_dirlen) sanitize_paths
    /// = 1`. `module_dirlen` is the normalized module path's length without a
    /// chroot (:920), the inner path's after a `/./` split under one (:907), 0
    /// for a chroot without the split (:917), and 0 for a path of `/`
    /// (:926-927).
    pub(crate) fn sanitize_paths(&self) -> bool {
        self.pinned_sanitize_paths.unwrap_or_else(|| {
            if self.use_chroot {
                self.has_inside_chroot_split()
            } else {
                !is_filesystem_root(&self.path)
            }
        })
    }

    /// Returns whether the module path carries an inside-chroot split marker
    /// (`/./`) with a non-empty inner path, mirroring upstream's
    /// `module_dirlen > 0`.
    ///
    /// upstream: clientserver.c:900-927 - when `use_chroot` is set and the
    /// module path contains a `/./` marker, the normalized inner path length
    /// (`module_dirlen`) is non-zero. A `/./` at the very end (empty inner
    /// path) normalizes to `/` and resets `module_dirlen` back to 0.
    fn has_inside_chroot_split(&self) -> bool {
        self.path
            .to_str()
            .and_then(|path| path.split_once("/./"))
            .is_some_and(|(_, inner)| inner.split('/').any(|part| !part.is_empty() && part != "."))
    }

    /// Returns the per-module log file path, if configured.
    ///
    /// This is upstream's `lp_log_file(module_id)`: the value already carries the
    /// global-section default inherited at resolution time (finish.rs). The
    /// daemon reopens its per-connection log sink to this path once the module
    /// is set up (`reopen_module_log_sink`, mirroring `log_init(1)` at
    /// clientserver.c:960).
    pub(crate) fn module_log_file(&self) -> Option<&Path> {
        self.log_file.as_deref()
    }

    /// Inherits incoming chmod from the global config if none is set locally.
    pub(in crate::daemon) fn inherit_incoming_chmod(&mut self, chmod: Option<&str>) {
        if self.incoming_chmod.is_none() {
            self.incoming_chmod = chmod.map(str::to_string);
        }
    }

    /// Inherits outgoing chmod from the global config if none is set locally.
    pub(in crate::daemon) fn inherit_outgoing_chmod(&mut self, chmod: Option<&str>) {
        if self.outgoing_chmod.is_none() {
            self.outgoing_chmod = chmod.map(str::to_string);
        }
    }

    /// Reconfigures the process-wide syslog handle for this module's connection
    /// when the module carries a resolved `syslog tag` or `syslog facility`,
    /// returning a guard that restores the daemon-global logger on drop.
    ///
    /// Returns `None` when the module neither overrides nor inherits an explicit
    /// syslog value, leaving the startup logger untouched. An unrecognised
    /// facility name resolves to the default facility, mirroring upstream's
    /// P_ENUM keep-default behaviour.
    ///
    /// upstream: log.c:193-212 `log_init(1)` closes syslog when the module's tag
    /// or facility differs, and `syslog_init()` (log.c:143-155) reopens it via
    /// `openlog(lp_syslog_tag(module_id), LOG_PID, lp_syslog_facility(module_id))`.
    #[cfg(unix)]
    pub(in crate::daemon) fn reconfigure_syslog(
        &self,
    ) -> Option<logging_sink::syslog::SyslogReconfigGuard> {
        use logging_sink::syslog::{DEFAULT_SYSLOG_TAG, SyslogConfig, SyslogFacility};

        if self.syslog_tag.is_none() && self.syslog_facility.is_none() {
            return None;
        }

        let facility = self
            .syslog_facility
            .as_deref()
            .and_then(SyslogFacility::from_name)
            .unwrap_or_default();
        let tag = self.syslog_tag.as_deref().unwrap_or(DEFAULT_SYSLOG_TAG);
        Some(SyslogConfig::new(facility, tag).reconfigure())
    }
}

#[cfg(test)]
#[allow(dead_code)]
impl ModuleDefinition {
    /// Returns the list of authorized users.
    pub(crate) fn auth_users(&self) -> &[AuthUser] {
        &self.auth_users
    }

    /// Returns the secrets file path.
    pub(crate) fn secrets_file(&self) -> Option<&Path> {
        self.secrets_file.as_deref()
    }

    /// Returns the module name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Returns the list of refused options.
    pub(crate) fn refused_options(&self) -> &[String] {
        &self.refuse_options
    }

    /// Returns whether the module is read-only.
    pub(crate) fn read_only(&self) -> bool {
        self.read_only
    }

    /// Returns whether the module is write-only.
    pub(crate) fn write_only(&self) -> bool {
        self.write_only
    }

    /// Returns whether the `numeric ids` directive was explicitly enabled.
    ///
    /// An unset directive reports `false` here; the chroot-defaulting that can
    /// still force numeric ids on for the session lives in
    /// `apply_module_transfer_directives`, which reads the raw tri-state field.
    pub(crate) fn numeric_ids(&self) -> bool {
        self.numeric_ids.unwrap_or(false)
    }

    /// Returns the configured UID override.
    pub(crate) fn uid(&self) -> Option<u32> {
        self.uid
    }

    /// Returns the primary GID of the configured override, if any.
    ///
    /// For a `gid = *` directive the primary group is only known after
    /// resolving the target uid at drop time, so this returns `None`.
    pub(crate) fn gid(&self) -> Option<u32> {
        match self.gid.as_ref() {
            Some(GidSetting::List(list)) => list.first().copied(),
            Some(GidSetting::AllUserGroups { .. }) | None => None,
        }
    }

    /// Returns the configured timeout in seconds.
    pub(crate) fn timeout(&self) -> Option<NonZeroU64> {
        self.timeout
    }

    /// Returns whether the module is listable.
    pub(crate) fn listable(&self) -> bool {
        self.listable
    }

    /// Returns whether chroot is enabled.
    pub(crate) fn use_chroot(&self) -> bool {
        self.use_chroot
    }

    /// Returns the incoming chmod string.
    pub(crate) fn incoming_chmod(&self) -> Option<&str> {
        self.incoming_chmod.as_deref()
    }

    /// Returns the outgoing chmod string.
    pub(crate) fn outgoing_chmod(&self) -> Option<&str> {
        self.outgoing_chmod.as_deref()
    }

    /// Returns whether fake super is enabled.
    pub(crate) fn fake_super(&self) -> bool {
        self.fake_super
    }

    /// Returns the munge symlinks override setting.
    pub(crate) fn munge_symlinks(&self) -> Option<bool> {
        self.munge_symlinks
    }

    /// Returns the max verbosity cap.
    pub(crate) fn max_verbosity(&self) -> i32 {
        self.max_verbosity
    }

    /// Returns whether I/O errors during delete are ignored.
    pub(crate) fn ignore_errors(&self) -> bool {
        self.ignore_errors
    }

    /// Returns whether non-readable files are silently skipped.
    pub(crate) fn ignore_nonreadable(&self) -> bool {
        self.ignore_nonreadable
    }

    /// Returns whether transfer logging is enabled.
    pub(crate) fn transfer_logging(&self) -> bool {
        self.transfer_logging
    }

    /// Returns the log format string.
    pub(crate) fn log_format(&self) -> Option<&str> {
        self.log_format.as_deref()
    }

    /// Returns the log file path.
    pub(crate) fn log_file(&self) -> Option<&Path> {
        self.log_file.as_deref()
    }

    /// Returns the dont-compress glob patterns.
    pub(crate) fn dont_compress(&self) -> Option<&str> {
        self.dont_compress.as_deref()
    }

    /// Returns the early exec command.
    pub(crate) fn early_exec(&self) -> Option<&str> {
        self.early_exec.as_deref()
    }

    /// Returns the pre-transfer exec command.
    pub(crate) fn pre_xfer_exec(&self) -> Option<&str> {
        self.pre_xfer_exec.as_deref()
    }

    /// Returns the post-transfer exec command.
    pub(crate) fn post_xfer_exec(&self) -> Option<&str> {
        self.post_xfer_exec.as_deref()
    }

    /// Returns the name converter program path.
    pub(crate) fn name_converter(&self) -> Option<&str> {
        self.name_converter.as_deref()
    }

    /// Returns the temp directory path.
    pub(crate) fn temp_dir(&self) -> Option<&str> {
        self.temp_dir.as_deref()
    }

    /// Returns the charset for filename conversion.
    pub(crate) fn charset(&self) -> Option<&str> {
        self.charset.as_deref()
    }

    /// Returns whether forward DNS lookup is enabled.
    pub(crate) fn forward_lookup(&self) -> bool {
        self.forward_lookup
    }

    /// Returns whether strict modes are enabled for secrets file.
    pub(crate) fn strict_modes(&self) -> bool {
        self.strict_modes
    }

    /// Returns the exclude-from file path.
    pub(crate) fn exclude_from(&self) -> Option<&Path> {
        self.exclude_from.as_deref()
    }

    /// Returns the include-from file path.
    pub(crate) fn include_from(&self) -> Option<&Path> {
        self.include_from.as_deref()
    }

    /// Returns the direct filter rules.
    #[allow(dead_code)]
    pub(crate) fn filter(&self) -> &[String] {
        &self.filter
    }

    /// Returns the direct exclude rules.
    #[allow(dead_code)]
    pub(crate) fn exclude(&self) -> &[String] {
        &self.exclude
    }

    /// Returns the direct include rules.
    #[allow(dead_code)]
    pub(crate) fn include(&self) -> &[String] {
        &self.include
    }

    /// Returns the module's `open noatime` setting; `None` when unset.
    pub(crate) fn open_noatime(&self) -> Option<bool> {
        self.open_noatime
    }
}

/// Whether `path` names `/`, which upstream's `normalize_path` reduces to a
/// one-byte `module_dir` (clientserver.c:926-927).
fn is_filesystem_root(path: &Path) -> bool {
    path.has_root()
        && path.components().all(|c| {
            matches!(
                c,
                std::path::Component::RootDir | std::path::Component::CurDir
            )
        })
}
