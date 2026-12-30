use std::ffi::{OsStr, OsString};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ::metadata::{ChmodModifiers, GroupMapping, ModifyWindow, UserMapping};
use compress::algorithm::CompressionAlgorithm;
use compress::zlib::CompressionLevel;

use super::builder::ClientConfigBuilder;
use super::{
    AddressMode, BandwidthLimit, BindAddress, CompressRequest, CompressionSetting, DeleteMode,
    FilesFromSource, FilterRuleSpec, IconvSetting, ListedNames, ReferenceDirectory,
    StrongChecksumChoice, TcpFastOpenMode, TransferTimeout,
};

/// Configuration describing the requested client operation.
///
/// This structure encapsulates all transfer settings supplied by the caller,
/// from source and destination paths to preservation flags, filter rules, and
/// network options. Instances are typically constructed via [`ClientConfig::builder()`]
/// to enable incremental configuration through a fluent builder API.
///
/// The fields correspond to the option set parsed by upstream `options.c` and
/// transmitted to the remote side via `options.c:server_options()`.
///
/// # Examples
///
/// Basic local copy:
///
/// ```ignore
/// use core::client::ClientConfig;
///
/// let config = ClientConfig::builder()
///     .transfer_args(["source/", "dest/"])
///     .recursive(true)
///     .preserve_times(true)
///     .build();
/// ```
///
/// Transfer with deletion and compression:
///
/// ```ignore
/// use core::client::{ClientConfig, DeleteMode, CompressionSetting};
/// use compress::zlib::CompressionLevel;
///
/// let config = ClientConfig::builder()
///     .transfer_args(["source/", "dest/"])
///     .delete_mode(DeleteMode::Before)
///     .compression_setting(CompressionSetting::level(CompressionLevel::Default))
///     .build();
/// ```
///
/// # See Also
///
/// - [`ClientConfigBuilder`] for the builder interface
/// - [`run_client`](crate::client::run_client) for executing transfers with this configuration
pub struct ClientConfig {
    pub(super) transfer_args: Vec<OsString>,
    pub(super) dry_run: bool,
    pub(super) delete_mode: DeleteMode,
    pub(super) delete_excluded: bool,
    pub(super) delete_missing_args: bool,
    pub(super) ignore_errors: bool,
    pub(super) max_delete: Option<u64>,
    pub(super) recursive: bool,
    pub(super) dirs: bool,
    pub(super) dirs_explicit: bool,
    /// The local sender's own config when `-M` gave this, the receiver's, a
    /// different option set.
    pub(super) local_sender: Option<Box<Self>>,
    pub(super) min_file_size: Option<u64>,
    pub(super) max_file_size: Option<u64>,
    pub(super) block_size_override: Option<NonZeroU32>,
    pub(super) rayon_threads: Option<NonZeroUsize>,
    pub(super) tokio_threads: Option<NonZeroUsize>,
    pub(super) max_alloc: Option<u64>,
    /// The `--max-alloc` value as the operator spelled it, forwarded to the
    /// peer unresolved.
    pub(super) max_alloc_arg: Option<String>,
    pub(super) modify_window: Option<i64>,
    pub(super) remove_source_files: bool,
    /// Whether the user spelled the deprecated `--remove-sent-files` alias (and
    /// it was not overridden by a later `--remove-source-files`). Selects which
    /// spelling `server_options()` forwards on the wire.
    ///
    /// upstream: options.c:785 (option table sets `remove_source_files = 2`) and
    /// options.c:3731-3734 (emit `--remove-sent-files` when the value is 2).
    pub(super) remove_sent_files: bool,
    /// Whether the explicit `--out-format` / `--log-format` string contains the
    /// Whether the resolved out-format string carries the `%i` (itemize)
    /// directive. Mirrors upstream `stdout_format_has_i`, derived from the
    /// resolved format string (not the `-i` flag): an explicit `--out-format`
    /// without `%i` clears it even under `-i`, while `-i` alone installs the
    /// default `"%i %n%L"` format. Drives the `--log-format=%i` server arg.
    ///
    /// upstream: options.c:2967-2979 (`stdout_format_has_i`) and
    /// options.c:3502-3505 (emit `--log-format=%i`).
    pub(super) out_format_forwards_i: bool,
    /// A custom `--out-format` template was given, so remote per-file output is
    /// routed through the client's out-format renderer (collected as events)
    /// rather than printed as the server's default preformatted line.
    pub(super) render_out_format_locally: bool,
    /// `%o` (operation) directive but not `%i`. Drives the `--log-format=%o`
    /// server arg so the remote emits matching operation output.
    ///
    /// upstream: options.c:2997-2998 (`stdout_format_has_o_or_i`) and
    /// options.c:3506-3507 (emit `--log-format=%o`).
    pub(super) out_format_has_operation: bool,
    /// Whether an explicit `--out-format` / `--log-format` string was given that
    /// contains neither `%i` nor `%o`. Drives the placeholder `--log-format=X`
    /// server arg (further gated on the client not being verbose).
    ///
    /// upstream: options.c:3508-3509 (emit `--log-format=X` when `!verbose`).
    pub(super) out_format_placeholder: bool,
    pub(super) bandwidth_limit: Option<BandwidthLimit>,
    pub(super) preserve_owner: bool,
    pub(super) preserve_group: bool,
    pub(super) preserve_executability: bool,
    pub(super) preserve_permissions: bool,
    pub(super) fake_super: bool,
    pub(super) super_mode: Option<bool>,
    pub(super) preserve_times: bool,
    /// Access-time preservation level: 0 = off, 1 = `-U`, 2 = `-UU`.
    pub(super) preserve_atimes: u8,
    pub(super) preserve_crtimes: bool,
    pub(super) owner_override: Option<u32>,
    pub(super) group_override: Option<u32>,
    pub(super) copy_as: Option<OsString>,
    pub(super) chmod: Option<ChmodModifiers>,
    pub(super) user_mapping: Option<UserMapping>,
    pub(super) group_mapping: Option<GroupMapping>,
    pub(super) omit_dir_times: bool,
    pub(super) omit_link_times: bool,
    pub(super) compress: bool,
    pub(super) compression_algorithm: CompressionAlgorithm,
    /// Whether the user explicitly specified `--compress-choice`.
    ///
    /// Distinguishes "user chose zstd" from "zstd is the default."
    /// Required for correct forwarding to the remote peer - upstream
    /// `options.c:3548-3553` only sends `--compress-choice` / `--new-compress`
    /// / `--old-compress` when the user explicitly selected an algorithm.
    pub(super) explicit_compress_choice: bool,
    /// Raw `--compress-choice` name as typed by the user (e.g. `"zlibx"`).
    ///
    /// [`CompressionAlgorithm`] folds `zlibx` into `Zlib` because the two
    /// share the deflate codec, so the enum alone cannot reproduce upstream's
    /// verbatim `compress_choice` name in the `--debug=NSTR` summary. Upstream
    /// prints the user-supplied string (`compat.c:211-225`), so this preserves
    /// it. `None` means the algorithm was the negotiated/default choice, in
    /// which case the summary derives the name from the algorithm.
    pub(super) compress_choice_name: Option<String>,
    /// Upstream's option-parse compression state, set by the CLI. `None`
    /// derives it from the fields above (programmatic configurations).
    pub(super) compress_request: Option<CompressRequest>,
    pub(super) compression_level: Option<CompressionLevel>,
    pub(super) compression_setting: CompressionSetting,
    /// Worker thread count requested via `--compress-threads=N` (zstd's
    /// `ZSTD_c_nbWorkers`). Propagated to the token encoder of both the
    /// local copy engine and the wire protocol (`CompressedTokenEncoder`).
    ///
    /// Upstream: `options.c:98 do_compression_threads`,
    /// `token.c:752 ZSTD_c_nbWorkers`.
    pub(super) compression_threads: Option<std::num::NonZeroU8>,
    /// `--skip-compress` value forwarded verbatim to the remote sender.
    ///
    /// `Some` only when the option was given, matching upstream's NULL
    /// `skip_compress` global (options.c:176).
    pub(super) skip_compress_spec: Option<OsString>,
    /// Whether `-C` / `--cvs-exclude` was requested (upstream `cvs_exclude`).
    pub(super) cvs_exclude: bool,
    pub(super) open_noatime: bool,
    pub(super) whole_file: Option<bool>,
    pub(super) checksum: bool,
    pub(super) checksum_choice: StrongChecksumChoice,
    pub(super) checksum_seed: Option<i32>,
    pub(super) size_only: bool,
    pub(super) ignore_times: bool,
    pub(super) ignore_existing: bool,
    pub(super) existing_only: bool,
    pub(super) ignore_missing_args: bool,
    pub(super) update: bool,
    pub(super) numeric_ids: bool,
    pub(super) preallocate: bool,
    pub(super) preserve_hard_links: u8,
    pub(super) preserve_symlinks: bool,
    pub(super) filter_rules: Vec<FilterRuleSpec>,
    pub(super) cvs_session: ::filters::CvsSession,
    pub(super) debug_flags: Vec<OsString>,
    pub(super) info_flags: Vec<OsString>,
    pub(super) sparse: bool,
    pub(super) sparse_detect: engine::SparseDetectStrategy,
    pub(super) fuzzy_level: u8,
    pub(super) copy_links: bool,
    pub(super) copy_dirlinks: bool,
    pub(super) copy_unsafe_links: bool,
    pub(super) keep_dirlinks: bool,
    pub(super) safe_links: bool,
    pub(super) munge_links: bool,
    pub(super) insecure_links: bool,
    pub(super) confine_root: Option<PathBuf>,
    pub(super) trust_sender: bool,
    pub(super) relative_paths: bool,
    pub(super) one_file_system: u8,
    pub(super) implied_dirs: bool,
    pub(super) mkpath: bool,
    pub(super) prune_empty_dirs: bool,
    pub(super) qsort: bool,
    pub(super) inc_recursive_send: bool,
    pub(super) verbosity: u8,
    pub(super) progress: bool,
    pub(super) stats: bool,
    pub(super) human_readable: bool,
    pub(super) partial: bool,
    pub(super) partial_dir: Option<PathBuf>,
    pub(super) temp_directory: Option<PathBuf>,
    pub(super) backup: bool,
    pub(super) backup_dir: Option<PathBuf>,
    pub(super) backup_suffix: Option<OsString>,
    pub(super) delay_updates: bool,
    pub(super) delay_symlinks: bool,
    pub(super) niceness: crate::niceness::PriorityOptions,
    pub(super) inplace: bool,
    pub(super) append: bool,
    pub(super) append_verify: bool,
    pub(super) force_replacements: bool,
    pub(super) fsync: bool,
    pub(super) io_uring_policy: fast_io::IoUringPolicy,
    pub(super) io_uring_depth: Option<u32>,
    pub(super) cow_policy: fast_io::CowPolicy,
    pub(super) zero_copy_policy: fast_io::ZeroCopyPolicy,
    pub(super) parallel_delta_scan: bool,
    pub(super) itemize_changes: bool,
    pub(super) itemize_unchanged: bool,
    pub(super) force_event_collection: bool,
    pub(super) wire_totals: Option<engine::local_copy::WireTotals>,
    pub(super) preserve_devices: bool,
    pub(super) copy_devices: bool,
    pub(super) write_devices: bool,
    pub(super) preserve_specials: bool,
    /// `--drop-D`: receiver refuses to create devices/specials.
    pub(super) drop_devices: bool,
    pub(super) list_only: bool,
    /// Whether the user passed `--list-only` explicitly (upstream `list_only > 1`).
    ///
    /// Distinct from `list_only`, which is also set implicitly for a single
    /// source with no destination. Only the explicit form is forwarded to the
    /// remote as `--list-only` (upstream `options.c:3477-3478`).
    pub(super) list_only_arg: bool,
    /// Whether `-q` / `--quiet` was passed (upstream `quiet`).
    pub(super) quiet: bool,
    /// Tri-state for `--msgs2stderr` / `--no-msgs2stderr` (upstream `msgs2stderr`).
    ///
    /// `None` is the default (upstream value 2); `Some(true)` is `--msgs2stderr`
    /// (value 1); `Some(false)` is `--no-msgs2stderr` (value 0).
    pub(super) msgs2stderr: Option<bool>,
    pub(super) address_mode: AddressMode,
    pub(super) timeout: TransferTimeout,
    pub(super) connect_timeout: TransferTimeout,
    pub(super) stop_at: Option<SystemTime>,
    pub(super) link_dest_paths: Vec<PathBuf>,
    pub(super) reference_directories: Vec<ReferenceDirectory>,
    pub(super) connect_program: Option<OsString>,
    pub(super) bind_address: Option<BindAddress>,
    pub(super) sockopts: Option<OsString>,
    pub(super) tcp_fastopen: TcpFastOpenMode,
    /// `--port=PORT` - the daemon port to use when the target names none.
    ///
    /// upstream: `options.c` stores `--port` in `rsync_port`, and
    /// `main.c:1809` `start_socket_client()` passes it to `open_socket_out*`
    /// for every daemon connection. An explicit `:port` in an `rsync://` URL
    /// still wins, matching upstream, which overwrites `rsync_port` while
    /// parsing the URL.
    pub(super) daemon_port: Option<u16>,
    /// Transport carrying the daemon protocol (`--quic` / `quic://`). QUIC is an
    /// opt-in oc extension compiled only under the `quic` feature; a default
    /// build always uses TCP, so the field is absent there.
    #[cfg(feature = "quic")]
    pub(super) daemon_transport: crate::client::Transport,
    /// `--quic-ca <PATH>` - private CA PEM bundle used to verify the daemon's
    /// QUIC certificate, the only QUIC trust anchor. `None` refuses every QUIC
    /// dial. Only present under the `quic` feature.
    #[cfg(feature = "quic")]
    pub(super) quic_ca: Option<PathBuf>,
    /// `--quic-cert <PATH>` - client certificate chain (PEM) presented to the
    /// daemon for mutual TLS. `None` presents no client certificate. Requires
    /// `quic_key`. Only present under the `quic` feature.
    #[cfg(feature = "quic")]
    pub(super) quic_cert: Option<PathBuf>,
    /// `--quic-key <PATH>` - private key (PEM) for the `quic_cert` client
    /// certificate. Only present under the `quic` feature.
    #[cfg(feature = "quic")]
    pub(super) quic_key: Option<PathBuf>,
    /// `--quic-cc <bbr|cubic|newreno>` - client endpoint congestion controller.
    /// `None` falls back to `OC_RSYNC_QUIC_CC` then the default (BBR). Only
    /// present under the `quic` feature.
    #[cfg(feature = "quic")]
    pub(super) quic_cc: Option<rsync_io::quic::CongestionAlgorithm>,
    /// `--quic-window <SIZE>` - client endpoint flow-control window in bytes.
    /// `None` falls back to `OC_RSYNC_QUIC_WINDOW` then the default. Only
    /// present under the `quic` feature.
    #[cfg(feature = "quic")]
    pub(super) quic_window: Option<u64>,
    /// `--quic-cipher <aes|chacha20>` - client cipher-suite family override.
    /// `None` keeps the CPU-adaptive default. Only present under the `quic`
    /// feature.
    #[cfg(feature = "quic")]
    pub(super) quic_cipher: Option<rsync_io::quic::QuicCipher>,
    pub(super) blocking_io: Option<bool>,
    pub(super) iconv: IconvSetting,
    pub(super) remote_shell: Option<Vec<OsString>>,
    pub(super) remote_shell_from_env: bool,
    pub(super) rsync_path: Option<OsString>,
    pub(super) early_input: Option<PathBuf>,
    pub(super) prefer_aes_gcm: Option<bool>,
    pub(super) protect_args: Option<bool>,
    /// `--old-args` / `--no-old-args` - pre-3.0 argument passing.
    ///
    /// The resolved `old_style_args` level. `Some(1)` passes filename arguments
    /// unescaped to the remote shell (space-separated paths split by `eval`);
    /// `Some(2)` disables every safe_arg escape; `Some(0)`/`None` are inactive.
    /// upstream: options.c:2023 OPT_OLD_ARGS, `RSYNC_OLD_ARGS` env var.
    pub(super) old_args: Option<u8>,
    pub(super) jump_hosts: Option<OsString>,
    pub(super) batch_config: Option<engine::batch::BatchConfig>,
    pub(super) files_from: FilesFromSource,
    pub(super) from0: bool,
    pub(super) empty_file_list: bool,
    pub(super) listed_names: Option<ListedNames>,
    pub(super) files_from_file: Option<protocol::FilesFromFile>,
    pub(super) no_motd: bool,
    /// Pre-loaded password override for daemon authentication.
    ///
    /// When `Some`, this password takes precedence over the `RSYNC_PASSWORD`
    /// environment variable during daemon handshake. Populated from
    /// `--password-command` or `--password-file` at the CLI layer.
    pub(super) password_override: Option<Vec<u8>>,
    /// Extra options forwarded to the remote rsync process via `-M` / `--remote-option`.
    ///
    /// Each entry is a complete option string (e.g. `--bwlimit=100`) appended
    /// verbatim to the server command line after all locally-derived arguments.
    /// upstream: `options.c:server_options()` appends `remote_options[]` at the
    /// end of the server argument vector.
    pub(super) remote_options: Vec<OsString>,
    pub(super) protocol_version: Option<protocol::ProtocolVersion>,
    #[cfg(feature = "embedded-ssh")]
    pub(super) embedded_ssh_config: Option<EmbeddedSshOptions>,
    #[cfg(all(any(unix, windows), feature = "acl"))]
    pub(super) preserve_acls: bool,
    /// Extended-attribute preservation level: 0 = off, 1 = `-X`, 2 = `-XX`.
    #[cfg(all(any(unix, windows), feature = "xattr"))]
    pub(super) preserve_xattrs: u8,
}

/// Options for the embedded SSH transport (russh-based).
///
/// These fields override defaults from `SshConfig` when the transfer
/// uses `ssh://` URLs with the `embedded-ssh` feature enabled. Fields
/// left as `None` use `SshConfig::default()` values.
#[cfg(feature = "embedded-ssh")]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EmbeddedSshOptions {
    /// Cipher preference list overriding hardware-detected defaults.
    pub ciphers: Vec<String>,
    /// Connection timeout in seconds (overrides `SshConfig` default of 30s).
    pub connect_timeout_secs: Option<u64>,
    /// Keepalive interval in seconds. `Some(0)` disables keepalives.
    pub keepalive_interval_secs: Option<u64>,
    /// Identity file paths for key-based authentication.
    pub identity_files: Vec<std::path::PathBuf>,
    /// Whether to disable SSH agent authentication.
    pub no_agent: bool,
    /// Host key verification policy (`yes`, `no`, `ask`).
    pub strict_host_key_checking: Option<String>,
    /// Prefer IPv6 for DNS resolution.
    pub prefer_ipv6: bool,
    /// Port override (takes precedence over port in the URL).
    pub port: Option<u16>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            transfer_args: Vec::new(),
            dry_run: false,
            delete_mode: DeleteMode::Disabled,
            delete_excluded: false,
            delete_missing_args: false,
            ignore_errors: false,
            max_delete: None,
            recursive: false,
            dirs: false,
            dirs_explicit: false,
            local_sender: None,
            min_file_size: None,
            max_file_size: None,
            block_size_override: None,
            rayon_threads: None,
            tokio_threads: None,
            max_alloc: None,
            max_alloc_arg: None,
            modify_window: None,
            remove_source_files: false,
            remove_sent_files: false,
            out_format_forwards_i: false,
            render_out_format_locally: false,
            out_format_has_operation: false,
            out_format_placeholder: false,
            bandwidth_limit: None,
            preserve_owner: false,
            preserve_group: false,
            preserve_executability: false,
            preserve_permissions: false,
            fake_super: false,
            super_mode: None,
            preserve_times: false,
            preserve_atimes: 0,
            preserve_crtimes: false,
            owner_override: None,
            group_override: None,
            copy_as: None,
            chmod: None,
            user_mapping: None,
            group_mapping: None,
            omit_dir_times: false,
            omit_link_times: false,
            compress: false,
            compression_algorithm: CompressionAlgorithm::default_algorithm(),
            explicit_compress_choice: false,
            compress_choice_name: None,
            compress_request: None,
            compression_level: None,
            compression_setting: CompressionSetting::default(),
            compression_threads: None,
            skip_compress_spec: None,
            cvs_exclude: false,
            open_noatime: false,
            whole_file: None,
            checksum: false,
            checksum_choice: StrongChecksumChoice::default(),
            checksum_seed: None,
            size_only: false,
            ignore_times: false,
            ignore_existing: false,
            existing_only: false,
            ignore_missing_args: false,
            update: false,
            numeric_ids: false,
            preallocate: false,
            preserve_hard_links: 0,
            preserve_symlinks: false,
            filter_rules: Vec::new(),
            cvs_session: ::filters::CvsSession::default(),
            debug_flags: Vec::new(),
            info_flags: Vec::new(),
            sparse: false,
            sparse_detect: engine::SparseDetectStrategy::Auto,
            fuzzy_level: 0,
            copy_links: false,
            copy_dirlinks: false,
            copy_unsafe_links: false,
            keep_dirlinks: false,
            safe_links: false,
            munge_links: false,
            insecure_links: false,
            confine_root: None,
            trust_sender: false,
            relative_paths: false,
            one_file_system: 0,
            implied_dirs: true,
            mkpath: false,
            prune_empty_dirs: false,
            qsort: false,
            inc_recursive_send: true,
            verbosity: 0,
            progress: false,
            stats: false,
            human_readable: false,
            partial: false,
            partial_dir: None,
            temp_directory: None,
            backup: false,
            backup_dir: None,
            backup_suffix: None,
            delay_updates: false,
            delay_symlinks: false,
            niceness: crate::niceness::PriorityOptions::default(),
            inplace: false,
            append: false,
            append_verify: false,
            force_replacements: false,
            fsync: false,
            io_uring_policy: fast_io::IoUringPolicy::Auto,
            io_uring_depth: None,
            cow_policy: fast_io::CowPolicy::Auto,
            zero_copy_policy: fast_io::ZeroCopyPolicy::Auto,
            parallel_delta_scan: true,
            itemize_changes: false,
            itemize_unchanged: false,
            force_event_collection: false,
            wire_totals: None,
            preserve_devices: false,
            copy_devices: false,
            write_devices: false,
            preserve_specials: false,
            drop_devices: false,
            list_only: false,
            list_only_arg: false,
            quiet: false,
            msgs2stderr: None,
            address_mode: AddressMode::Default,
            timeout: TransferTimeout::Default,
            connect_timeout: TransferTimeout::Default,
            stop_at: None,
            link_dest_paths: Vec::new(),
            reference_directories: Vec::new(),
            connect_program: None,
            bind_address: None,
            sockopts: None,
            tcp_fastopen: TcpFastOpenMode::Auto,
            daemon_port: None,
            #[cfg(feature = "quic")]
            daemon_transport: crate::client::Transport::Tcp,
            #[cfg(feature = "quic")]
            quic_ca: None,
            #[cfg(feature = "quic")]
            quic_cert: None,
            #[cfg(feature = "quic")]
            quic_key: None,
            #[cfg(feature = "quic")]
            quic_cc: None,
            #[cfg(feature = "quic")]
            quic_window: None,
            #[cfg(feature = "quic")]
            quic_cipher: None,
            blocking_io: None,
            iconv: IconvSetting::Unspecified,
            remote_shell: None,
            remote_shell_from_env: false,
            rsync_path: None,
            early_input: None,
            prefer_aes_gcm: None,
            protect_args: None,
            old_args: None,
            jump_hosts: None,
            batch_config: None,
            files_from: FilesFromSource::None,
            from0: false,
            empty_file_list: false,
            listed_names: None,
            files_from_file: None,
            no_motd: false,
            password_override: None,
            remote_options: Vec::new(),
            protocol_version: None,
            #[cfg(feature = "embedded-ssh")]
            embedded_ssh_config: None,
            #[cfg(all(any(unix, windows), feature = "acl"))]
            preserve_acls: false,
            #[cfg(all(any(unix, windows), feature = "xattr"))]
            preserve_xattrs: 0,
        }
    }
}

impl ClientConfig {
    /// Creates a new [`ClientConfigBuilder`].
    #[must_use]
    pub fn builder() -> ClientConfigBuilder {
        ClientConfigBuilder::default().recursive(true)
    }

    /// Returns the configured iconv setting.
    #[must_use]
    pub const fn iconv(&self) -> &IconvSetting {
        &self.iconv
    }

    /// Reports whether recursive traversal is enabled.
    #[must_use]
    #[doc(alias = "--recursive")]
    #[doc(alias = "-r")]
    pub const fn recursive(&self) -> bool {
        self.recursive
    }

    /// Reports whether symlinks should be copied as symlinks.
    #[must_use]
    #[doc(alias = "--links")]
    #[doc(alias = "-l")]
    pub const fn links(&self) -> bool {
        self.preserve_symlinks
    }

    /// Reports whether directory entries should be copied when recursion is disabled.
    ///
    /// Folds in `--files-from`: upstream forces `xfer_dirs = 1` whenever a
    /// files-from source is active and `--dirs`/`--no-dirs` was left unset, so
    /// the bare directories named in the list are transferred rather than
    /// skipped by the `!xfer_dirs` guard in `flist.c:3061`.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2764-2768` - `if (files_from) { if (xfer_dirs < 0) xfer_dirs = 1; }`
    #[must_use]
    #[doc(alias = "--dirs")]
    #[doc(alias = "-d")]
    pub const fn dirs(&self) -> bool {
        self.dirs || self.files_from.is_active()
    }

    /// Whether `--dirs`/`-d` was requested explicitly, i.e. upstream
    /// `xfer_dirs >= 2` rather than the `xfer_dirs = 1` that `--files-from`,
    /// recursion, or `--list-only` implies.
    ///
    /// [`Self::dirs`] answers "is `xfer_dirs` non-zero", which is what the
    /// traversal paths need. The compact `d` letter needs the stronger question,
    /// because upstream packs it for an explicit `-d` but not for the implied
    /// level (`options.c:3368-3370`).
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:668` - `{"dirs", 'd', POPT_ARG_VAL, &xfer_dirs, 2, ...}`
    #[must_use]
    pub const fn dirs_explicit(&self) -> bool {
        self.dirs_explicit
    }

    /// Gives a local transfer's sender half its own config; `self` stays the
    /// receiver's.
    ///
    /// upstream: pipe.c:144-149 local_child() re-runs parse_arguments() over
    /// the `-M` values in the forked receiver only.
    #[must_use]
    pub fn with_local_sender(mut self, sender: Self) -> Self {
        self.local_sender = Some(Box::new(sender));
        self
    }

    /// The local sender's own config, when it differs from this one.
    #[must_use]
    pub fn local_sender(&self) -> Option<&Self> {
        self.local_sender.as_deref()
    }

    /// Applies the settings a local copy's parent and `--server` child run
    /// with: whole-file forced on when left unset, and no secluded args,
    /// since no remote shell sits between them.
    ///
    /// upstream: main.c:688-689 do_cmd() - `if (whole_file < 0 && !write_batch)
    /// whole_file = 1;` before `local_child()`; options.c:3474 cuts the
    /// protected args only `if (protect_args && !local_server)`.
    pub(crate) fn apply_local_child_defaults(&mut self) {
        if self.whole_file.is_none() && self.batch_config.is_none() {
            self.whole_file = Some(true);
        }
        self.protect_args = None;
    }
}

mod arguments;
mod deletion;
mod filters;
mod metadata;
mod network;
mod output;
mod partials;
mod paths;
mod performance;
mod preservation;
mod selection;
mod validation;
