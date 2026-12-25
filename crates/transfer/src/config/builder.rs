//! Builder pattern for constructing [`ServerConfig`](super::ServerConfig) with validation.
//!
//! All setter methods take `&mut self` and return `&mut Self` for chaining.
//! The [`build`](ServerConfigBuilder::build) method validates invariants before
//! returning the final configuration.
//!
//! # Example
//!
//! ```rust
//! use transfer::config::ServerConfigBuilder;
//! use transfer::ServerRole;
//!
//! let config = ServerConfigBuilder::new()
//!     .role(ServerRole::Receiver)
//!     .flag_string("-logDtpre.")
//!     .build()
//!     .expect("valid config");
//! ```

use std::ffi::OsString;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::SystemTime;

use compress::zlib::CompressionLevel;
use metadata::{ChmodModifiers, GroupMapping, ModifyWindow, UserMapping};
use protocol::FilenameConverter;
use protocol::ProtocolVersion;
use protocol::filters::FilterRuleWireFormat;

use super::error::BuilderError;
use super::{
    ConnectionConfig, DeletionConfig, FileSelectionConfig, ReferenceDirectory, ServerConfig,
    WriteConfig,
};
use crate::flags::ParsedServerFlags;
use crate::role::ServerRole;

/// Builder for constructing [`ServerConfig`] with validation at build time.
///
/// Uses `&mut self` setters that return `&mut Self` for ergonomic chaining.
/// Call [`build`](Self::build) to validate invariants and produce the config.
///
/// # Validation
///
/// The [`build`](Self::build) method checks:
/// - `--inplace` and `--delay-updates` are mutually exclusive
/// - `--append` and `--partial-dir` are mutually exclusive
/// - `min_file_size` must not exceed `max_file_size`
///
/// # Example
///
/// ```rust
/// use transfer::config::ServerConfigBuilder;
/// use transfer::ServerRole;
///
/// let config = ServerConfigBuilder::new()
///     .role(ServerRole::Generator)
///     .flag_string("-rv")
///     .args(vec![std::ffi::OsString::from("/path")])
///     .build()
///     .expect("valid config");
/// ```
#[derive(Clone, Debug)]
pub struct ServerConfigBuilder {
    role: ServerRole,
    protocol: ProtocolVersion,
    flag_string: String,
    flags: ParsedServerFlags,
    args: Vec<OsString>,
    connection: ConnectionConfig,
    reference_directories: Vec<ReferenceDirectory>,
    deletion: DeletionConfig,
    write: WriteConfig,
    checksum_seed: Option<i32>,
    checksum_choice: Option<protocol::ChecksumAlgorithm>,
    file_checksum_choice: Option<protocol::ChecksumAlgorithm>,
    block_size: Option<NonZeroU32>,
    trust_sender: bool,
    stop_at: Option<SystemTime>,
    qsort: bool,
    has_partial_dir: bool,
    partial_dir: Option<PathBuf>,
    backup_dir: Option<std::path::PathBuf>,
    backup_suffix: Option<String>,
    daemon_filter_rules: Vec<FilterRuleWireFormat>,
    file_selection: FileSelectionConfig,
    do_stats: bool,
    temp_dir: Option<PathBuf>,
    fake_super: bool,
    super_mode: Option<bool>,
    daemon_incoming_chmod: Option<ChmodModifiers>,
    daemon_outgoing_chmod: Option<ChmodModifiers>,
    chmod: Option<ChmodModifiers>,
    user_mapping: Option<UserMapping>,
    group_mapping: Option<GroupMapping>,
    munge_symlinks: bool,
    sanitize_paths: bool,
}

impl Default for ServerConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerConfigBuilder {
    /// Creates a new builder with default values.
    #[must_use]
    pub fn new() -> Self {
        Self {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::NEWEST,
            flag_string: String::new(),
            flags: ParsedServerFlags::default(),
            args: Vec::new(),
            connection: ConnectionConfig::default(),
            reference_directories: Vec::new(),
            deletion: DeletionConfig::default(),
            write: WriteConfig::default(),
            checksum_seed: None,
            checksum_choice: None,
            file_checksum_choice: None,
            block_size: None,
            trust_sender: false,
            stop_at: None,
            qsort: false,
            has_partial_dir: false,
            partial_dir: None,
            backup_dir: None,
            backup_suffix: None,
            daemon_filter_rules: Vec::new(),
            file_selection: FileSelectionConfig::default(),
            do_stats: false,
            temp_dir: None,
            fake_super: false,
            super_mode: None,
            daemon_incoming_chmod: None,
            daemon_outgoing_chmod: None,
            chmod: None,
            user_mapping: None,
            group_mapping: None,
            munge_symlinks: false,
            sanitize_paths: false,
        }
    }

    /// Sets the server-side role (receiver or generator).
    pub fn role(&mut self, role: ServerRole) -> &mut Self {
        self.role = role;
        self
    }

    /// Sets the requested protocol version.
    pub fn protocol(&mut self, protocol: ProtocolVersion) -> &mut Self {
        self.protocol = protocol;
        self
    }

    /// Sets the raw compact flag string.
    pub fn flag_string(&mut self, flag_string: &str) -> &mut Self {
        flag_string.clone_into(&mut self.flag_string);
        self
    }

    /// Sets the parsed server flags.
    pub fn flags(&mut self, flags: ParsedServerFlags) -> &mut Self {
        self.flags = flags;
        self
    }

    /// Enables or disables the opt-in parallel sender-side delta scan.
    ///
    /// Local sender optimization only (see
    /// [`ParsedServerFlags::parallel_delta_scan`]). Mutates just this flag, so
    /// it must be called after [`Self::flags`] to survive a wholesale flag
    /// replacement. Defaults to off.
    pub fn parallel_delta_scan(&mut self, enabled: bool) -> &mut Self {
        self.flags.parallel_delta_scan = enabled;
        self
    }

    /// Sets the positional arguments passed to the server.
    pub fn args(&mut self, args: Vec<OsString>) -> &mut Self {
        self.args = args;
        self
    }

    /// Sets the full connection configuration.
    pub fn connection(&mut self, connection: ConnectionConfig) -> &mut Self {
        self.connection = connection;
        self
    }

    /// Enables or disables client mode.
    pub fn client_mode(&mut self, enabled: bool) -> &mut Self {
        self.connection.client_mode = enabled;
        self
    }

    /// Marks the transfer as occurring over a daemon connection.
    pub fn is_daemon_connection(&mut self, enabled: bool) -> &mut Self {
        self.connection.is_daemon_connection = enabled;
        self
    }

    /// Sets filter rules to send to a remote daemon.
    pub fn filter_rules(&mut self, rules: Vec<FilterRuleWireFormat>) -> &mut Self {
        self.connection.filter_rules = rules;
        self
    }

    /// Records the client's requested remote source args as implied includes
    /// used to validate the received file list (CVE-2022-29154).
    pub fn implied_source_args(&mut self, args: Vec<Vec<u8>>) -> &mut Self {
        self.connection.implied_source_args = args;
        self
    }

    /// Sets the filename encoding converter for `--iconv` support.
    pub fn iconv(&mut self, converter: Option<FilenameConverter>) -> &mut Self {
        self.connection.iconv = converter;
        self
    }

    /// Sets the optional compression level for zlib compression.
    pub fn compression_level(&mut self, level: Option<CompressionLevel>) -> &mut Self {
        self.connection.compression_level = level;
        self
    }

    /// Sets the explicit compression algorithm from `--compress-choice`.
    pub fn compress_choice(&mut self, algo: Option<protocol::CompressionAlgorithm>) -> &mut Self {
        self.connection.compress_choice = algo;
        self
    }

    /// Sets the zstd worker thread count from `--compress-threads=N`.
    ///
    /// Forwarded to `ZSTD_c_nbWorkers` when zstd is the negotiated
    /// compression algorithm.
    ///
    /// upstream: `options.c:93`, `token.c:752`
    pub fn compression_threads(&mut self, threads: Option<std::num::NonZeroU8>) -> &mut Self {
        self.connection.compression_threads = threads;
        self
    }

    /// Sets pre-read `--files-from` data for forwarding to a remote daemon.
    pub fn files_from_data(&mut self, data: Option<Vec<u8>>) -> &mut Self {
        self.connection.files_from_data = data;
        self
    }

    /// Sets the full deletion configuration.
    pub fn deletion(&mut self, deletion: DeletionConfig) -> &mut Self {
        self.deletion = deletion;
        self
    }

    /// Sets the maximum number of deletions allowed.
    pub fn max_delete(&mut self, max: Option<u64>) -> &mut Self {
        self.deletion.max_delete = max;
        self
    }

    /// Enables or disables deletion despite I/O errors.
    pub fn ignore_errors(&mut self, enabled: bool) -> &mut Self {
        self.deletion.ignore_errors = enabled;
        self
    }

    /// Enables or disables late (deferred) deletion.
    pub fn late_delete(&mut self, enabled: bool) -> &mut Self {
        self.deletion.late_delete = enabled;
        self
    }

    /// Enables or disables deletion of filter-excluded destination entries
    /// (`--delete-excluded`).
    pub fn delete_excluded(&mut self, enabled: bool) -> &mut Self {
        self.deletion.delete_excluded = enabled;
        self
    }

    /// Sets the full write configuration.
    pub fn write(&mut self, write: WriteConfig) -> &mut Self {
        self.write = write;
        self
    }

    /// Enables or disables fsync after writing each file.
    pub fn fsync(&mut self, enabled: bool) -> &mut Self {
        self.write.fsync = enabled;
        self
    }

    /// Enables or disables in-place writes (`--inplace`).
    pub fn inplace(&mut self, enabled: bool) -> &mut Self {
        self.write.inplace = enabled;
        self
    }

    /// Enables or disables per-file inplace for partial-dir basis files.
    pub fn inplace_partial(&mut self, enabled: bool) -> &mut Self {
        self.write.inplace_partial = enabled;
        self
    }

    /// Enables or disables writing data to device files.
    pub fn write_devices(&mut self, enabled: bool) -> &mut Self {
        self.write.write_devices = enabled;
        self
    }

    /// Enables or disables delayed file updates (`--delay-updates`).
    pub fn delay_updates(&mut self, enabled: bool) -> &mut Self {
        self.write.delay_updates = enabled;
        self
    }

    /// Sets the io_uring usage policy.
    pub fn io_uring_policy(&mut self, policy: fast_io::IoUringPolicy) -> &mut Self {
        self.write.io_uring_policy = policy;
        self
    }

    /// Sets the io_uring submission queue depth override.
    ///
    /// `None` keeps the default (64). `Some(n)` requires that `n` was
    /// validated via [`fast_io::validate_io_uring_depth`].
    pub fn io_uring_depth(&mut self, depth: Option<u32>) -> &mut Self {
        self.write.io_uring_depth = depth;
        self
    }

    /// Enables `--open-noatime` propagation for source-file reads.
    ///
    /// Linux/Android only; ignored on other platforms. Mirrors upstream
    /// `syscall.c:1603 do_open` / `syscall.c:2811 do_open_nofollow`.
    pub fn open_noatime(&mut self, enabled: bool) -> &mut Self {
        self.write.open_noatime = enabled;
        self
    }

    /// Sets the I/O-level zero-copy policy.
    pub fn zero_copy_policy(&mut self, policy: fast_io::ZeroCopyPolicy) -> &mut Self {
        self.write.zero_copy_policy = policy;
        self
    }

    /// Sets the reference directories for basis file lookup.
    pub fn reference_directories(&mut self, dirs: Vec<ReferenceDirectory>) -> &mut Self {
        self.reference_directories = dirs;
        self
    }

    /// Sets an optional user-specified checksum seed.
    pub fn checksum_seed(&mut self, seed: Option<i32>) -> &mut Self {
        self.checksum_seed = seed;
        self
    }

    /// Sets an optional checksum algorithm override.
    pub fn checksum_choice(&mut self, choice: Option<protocol::ChecksumAlgorithm>) -> &mut Self {
        self.checksum_choice = choice;
        self
    }

    /// Sets the whole-file checksum named by `--checksum-choice`.
    pub fn file_checksum_choice(
        &mut self,
        choice: Option<protocol::ChecksumAlgorithm>,
    ) -> &mut Self {
        self.file_checksum_choice = choice;
        self
    }

    /// Sets the fixed delta block length from `-B` / `--block-size`.
    ///
    /// Only the receiving side acts on it, at the one point that sizes the
    /// blocks it checksums. upstream: generator.c:757-758.
    pub fn block_size(&mut self, size: Option<NonZeroU32>) -> &mut Self {
        self.block_size = size;
        self
    }

    /// Enables or disables `--trust-sender`.
    pub fn trust_sender(&mut self, enabled: bool) -> &mut Self {
        self.trust_sender = enabled;
        self
    }

    /// Sets an optional wall-clock deadline for the transfer.
    pub fn stop_at(&mut self, deadline: Option<SystemTime>) -> &mut Self {
        self.stop_at = deadline;
        self
    }

    /// Enables or disables unstable sort for file lists (`--qsort`).
    pub fn qsort(&mut self, enabled: bool) -> &mut Self {
        self.qsort = enabled;
        self
    }

    /// Sets whether `--partial-dir` is configured.
    pub fn has_partial_dir(&mut self, enabled: bool) -> &mut Self {
        self.has_partial_dir = enabled;
        self
    }

    /// Sets the directory path for storing partial files on interrupt.
    pub fn partial_dir(&mut self, dir: Option<PathBuf>) -> &mut Self {
        self.partial_dir = dir;
        if self.partial_dir.is_some() {
            self.has_partial_dir = true;
        }
        self
    }

    /// Sets the backup directory path (`--backup-dir`).
    pub fn backup_dir(&mut self, dir: Option<std::path::PathBuf>) -> &mut Self {
        self.backup_dir = dir;
        self
    }

    /// Sets the backup file suffix (`--backup-suffix`).
    pub fn backup_suffix(&mut self, suffix: Option<String>) -> &mut Self {
        self.backup_suffix = suffix;
        self
    }

    /// Sets daemon-side filter rules from module configuration.
    pub fn daemon_filter_rules(&mut self, rules: Vec<FilterRuleWireFormat>) -> &mut Self {
        self.daemon_filter_rules = rules;
        self
    }

    /// Sets the full file selection configuration.
    pub fn file_selection(&mut self, config: FileSelectionConfig) -> &mut Self {
        self.file_selection = config;
        self
    }

    /// Sets the minimum file size filter.
    pub fn min_file_size(&mut self, size: Option<u64>) -> &mut Self {
        self.file_selection.min_file_size = size;
        self
    }

    /// Sets the maximum file size filter.
    pub fn max_file_size(&mut self, size: Option<u64>) -> &mut Self {
        self.file_selection.max_file_size = size;
        self
    }

    /// Enables or disables skipping files that already exist at the destination.
    pub fn ignore_existing(&mut self, enabled: bool) -> &mut Self {
        self.file_selection.ignore_existing = enabled;
        self
    }

    /// Enables or disables only updating existing files.
    pub fn existing_only(&mut self, enabled: bool) -> &mut Self {
        self.file_selection.existing_only = enabled;
        self
    }

    /// Enables or disables size-only comparison.
    pub fn size_only(&mut self, enabled: bool) -> &mut Self {
        self.file_selection.size_only = enabled;
        self
    }

    /// Sets the `--modify-window` mtime comparison tolerance in whole seconds.
    ///
    /// A negative `seconds` selects upstream's nanosecond-exact comparison
    /// (`modify_window < 0`, util1.c:1748).
    pub fn modify_window(&mut self, seconds: i64) -> &mut Self {
        self.file_selection.modify_window = ModifyWindow::from_secs(seconds);
        self
    }

    /// Sets the `--files-from` path for direct server-side reading.
    pub fn files_from_path(&mut self, path: Option<String>) -> &mut Self {
        self.file_selection.files_from_path = path;
        self
    }

    /// Enables or disables NUL-delimited `--files-from` input.
    pub fn from0(&mut self, enabled: bool) -> &mut Self {
        self.file_selection.from0 = enabled;
        self
    }

    /// Enables or disables silently skipping missing source entries.
    pub fn ignore_missing_args(&mut self, enabled: bool) -> &mut Self {
        self.file_selection.ignore_missing_args = enabled;
        self
    }

    /// Enables or disables deleting destination entries for missing sources.
    pub fn delete_missing_args(&mut self, enabled: bool) -> &mut Self {
        self.file_selection.delete_missing_args = enabled;
        self
    }

    /// Enables or disables detailed transfer statistics.
    pub fn do_stats(&mut self, enabled: bool) -> &mut Self {
        self.do_stats = enabled;
        self
    }

    /// Sets the temporary directory for receiving files.
    pub fn temp_dir(&mut self, dir: Option<PathBuf>) -> &mut Self {
        self.temp_dir = dir;
        self
    }

    /// Enables or disables daemon-side fake-super metadata storage.
    ///
    /// Sourced from the daemon module's `fake super = yes` directive in
    /// `rsyncd.conf(5)`. When true, ownership and special-file metadata are
    /// stored in the `user.rsync.%stat` xattr instead of being applied
    /// directly to inodes, allowing a non-root daemon receiver to preserve
    /// privileged metadata.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:1198-1201` - daemon `fake super = yes` demotes
    ///   `am_root` and forces `--fake-super` semantics on the receiver
    /// - `loadparm.c` - `fake super` module parameter
    pub fn fake_super(&mut self, enabled: bool) -> &mut Self {
        self.fake_super = enabled;
        self
    }

    /// Records `--super` (`Some(true)`) or `--no-super` (`Some(false)`).
    ///
    /// upstream: options.c:671-673 - the last of `--super`, `--no-super` and
    /// `--fake-super` decides `am_root`.
    pub fn super_mode(&mut self, mode: Option<bool>) -> &mut Self {
        self.super_mode = mode;
        self
    }

    /// Sets the parsed `incoming chmod = SPEC` modifiers from the daemon
    /// module definition.
    ///
    /// Push transfers (client to daemon) consult this value during file
    /// finalization to rewrite the destination mode according to the
    /// chmod-spec clauses. Pull transfers ignore it.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:rsync_module()` - `parse_chmod(lp_incoming_chmod(i), ...)`
    /// - `loadparm.c` - `incoming chmod` module parameter
    pub fn daemon_incoming_chmod(&mut self, modifiers: Option<ChmodModifiers>) -> &mut Self {
        self.daemon_incoming_chmod = modifiers;
        self
    }

    /// Sets the parsed `outgoing chmod = SPEC` modifiers from the daemon
    /// module definition.
    ///
    /// Pull transfers (daemon to client) consult this value when building
    /// the file list to rewrite the mode emitted on the wire. Push transfers
    /// ignore it.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:rsync_module()` - `parse_chmod(lp_outgoing_chmod(i), ...)`
    /// - `loadparm.c` - `outgoing chmod` module parameter
    pub fn daemon_outgoing_chmod(&mut self, modifiers: Option<ChmodModifiers>) -> &mut Self {
        self.daemon_outgoing_chmod = modifiers;
        self
    }

    /// Enables or disables symlink munging.
    ///
    /// When enabled, the daemon prepends `/rsyncd-munged/` to incoming
    /// symlink targets (receiver) and strips the prefix from outgoing
    /// symlink targets (sender) so symlinks cannot resolve outside the
    /// module root when followed.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:1070-1071` - daemon resolves `munge_symlinks` from
    ///   `lp_munge_symlinks()` and the `use_chroot` auto default.
    /// - `flist.c:499-502` - sender-side strip.
    /// - `flist.c:1521-1524` - receiver-side prepend.
    pub fn munge_symlinks(&mut self, enabled: bool) -> &mut Self {
        self.munge_symlinks = enabled;
        self
    }

    /// Sets whether received symlink targets are sanitized, as upstream's
    /// daemon does for a module whose path survives the chroot.
    ///
    /// # Upstream Reference
    ///
    /// - `clientserver.c:1071-1072` - `if (module_dirlen) sanitize_paths = 1`.
    /// - `flist.c:1557-1558` - receiver-side target sanitize.
    pub fn sanitize_paths(&mut self, enabled: bool) -> &mut Self {
        self.sanitize_paths = enabled;
        self
    }

    /// Validates the builder configuration.
    fn validate(&self) -> Result<(), BuilderError> {
        // upstream: options.c:2627-2637 - --delay-updates implies a partial dir, which
        // --inplace refuses
        if self.write.inplace && self.write.delay_updates {
            return Err(BuilderError::ConflictingOptions {
                option1: "--inplace",
                option2: "--delay-updates",
            });
        }

        // upstream: options.c:2606-2616, 2575-2582 - --append implies --inplace, which
        // conflicts with --partial-dir
        if self.flags.append && self.has_partial_dir {
            return Err(BuilderError::ConflictingOptions {
                option1: "--append",
                option2: "--partial-dir",
            });
        }

        // upstream: options.c:2630-2637 - `if (inplace) { if (partial_dir) {
        // "--inplace cannot be used with --partial-dir" }}`. --inplace writes
        // straight into the destination, so a partial-dir staging basis is
        // meaningless; upstream refuses the combination outright.
        if self.write.inplace && self.has_partial_dir {
            return Err(BuilderError::ConflictingOptions {
                option1: "--inplace",
                option2: "--partial-dir",
            });
        }

        if let (Some(min), Some(max)) = (
            self.file_selection.min_file_size,
            self.file_selection.max_file_size,
        ) && min > max
        {
            return Err(BuilderError::InvalidCombination {
                message: format!("min_file_size ({min}) cannot exceed max_file_size ({max})"),
            });
        }

        Ok(())
    }

    /// Validates the configuration and builds the [`ServerConfig`].
    ///
    /// # Errors
    ///
    /// Returns a [`BuilderError`] if:
    /// - `--inplace` and `--delay-updates` are both enabled
    /// - `--append` and `--partial-dir` are both enabled
    /// - `--inplace` and `--partial-dir` are both enabled
    /// - `min_file_size` exceeds `max_file_size`
    pub fn build(&self) -> Result<ServerConfig, BuilderError> {
        self.validate()?;
        Ok(self.build_unchecked())
    }

    /// Builds the [`ServerConfig`] without validation.
    ///
    /// Useful when the configuration is known to be valid or when
    /// validation should be skipped for performance.
    #[must_use]
    pub fn build_unchecked(&self) -> ServerConfig {
        ServerConfig {
            role: self.role,
            protocol: self.protocol,
            protocol_arg: None,
            flag_string: self.flag_string.clone(),
            flags: self.flags.clone(),
            args: self.args.clone(),
            connection: self.connection.clone(),
            reference_directories: self.reference_directories.clone(),
            deletion: self.deletion.clone(),
            write: self.write.clone(),
            checksum_seed: self.checksum_seed,
            checksum_choice: self.checksum_choice,
            file_checksum_choice: self.file_checksum_choice,
            block_size: self.block_size,
            trust_sender: self.trust_sender,
            stop_at: self.stop_at,
            qsort: self.qsort,
            no_inc_recurse: false,
            has_partial_dir: self.has_partial_dir,
            partial_dir: self.partial_dir.clone(),
            backup_dir: self.backup_dir.clone(),
            backup_suffix: self.backup_suffix.clone(),
            daemon_filter_rules: self.daemon_filter_rules.clone(),
            argv_filter_rules: Vec::new(),
            file_selection: self.file_selection.clone(),
            do_stats: self.do_stats,
            temp_dir: self.temp_dir.clone(),
            fake_super: self.fake_super,
            super_mode: self.super_mode,
            daemon_incoming_chmod: self.daemon_incoming_chmod.clone(),
            daemon_outgoing_chmod: self.daemon_outgoing_chmod.clone(),
            chmod: self.chmod.clone(),
            user_mapping: self.user_mapping.clone(),
            group_mapping: self.group_mapping.clone(),
            munge_symlinks: self.munge_symlinks,
            sanitize_paths: self.sanitize_paths,
        }
    }
}

impl ServerConfig {
    /// Creates a new [`ServerConfigBuilder`] for constructing a server configuration.
    ///
    /// # Example
    ///
    /// ```rust
    /// use transfer::ServerConfig;
    /// use transfer::ServerRole;
    ///
    /// let config = ServerConfig::builder()
    ///     .role(ServerRole::Generator)
    ///     .flag_string("-rv")
    ///     .build()
    ///     .expect("valid config");
    /// ```
    #[must_use]
    pub fn builder() -> ServerConfigBuilder {
        ServerConfigBuilder::new()
    }
}
