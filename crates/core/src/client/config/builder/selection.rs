use super::ClientConfigBuilder;

impl ClientConfigBuilder {
    builder_setter! {
        /// Sets the minimum file size to transfer.
        min_file_size: Option<u64>,
        /// Sets the maximum file size to transfer.
        max_file_size: Option<u64>,
        /// Sets the modification time tolerance used when comparing files.
        ///
        /// A negative value selects upstream's nanosecond-exact comparison.
        modify_window: Option<i64>,
        /// Enables or disables removal of source files after a successful transfer.
        remove_source_files: bool,
        /// Records that the deprecated `--remove-sent-files` spelling was the
        /// effective one, so the wire forwards that alias instead of the
        /// canonical `--remove-source-files`.
        ///
        /// upstream: options.c:3731-3734.
        remove_sent_files: bool,
        /// Enables or disables size-only change detection.
        size_only: bool,
        /// Enables or disables ignoring file timestamps during quick checks.
        ignore_times: bool,
        /// Enables or disables skipping of existing destination files.
        ignore_existing: bool,
        /// Enables or disables skipping creation of new destination entries.
        existing_only: bool,
        /// Enables or disables ignoring missing source arguments.
        ignore_missing_args: bool,
        /// Enables or disables deletion of destination entries for missing source arguments.
        delete_missing_args: bool,
        /// Enables or disables preservation of newer destination files.
        update: bool,
        /// Enables or disables preservation of source-relative path components.
        relative_paths: bool,
        /// Enables or disables recursive traversal of source directories.
        recursive: bool,
        /// Enables or disables copying of directory entries when recursion is disabled.
        ///
        /// This is upstream's resolved `xfer_dirs != 0`; see [`Self::dirs_explicit`]
        /// for the stronger "the user actually passed `-d`" signal.
        dirs: bool,
        /// Records that `--dirs`/`-d` was passed explicitly (upstream
        /// `xfer_dirs >= 2`) rather than implied by recursion, `--files-from`, or
        /// `--list-only`.
        dirs_explicit: bool,
        /// Sets the filesystem boundary traversal level (0=off, 1=single -x, 2=double -xx).
        one_file_system: u8,
        /// Enables destination path creation prior to copying.
        mkpath: bool,
        /// Enables or disables removal of conflicting destination entries prior to updates.
        force_replacements: bool,
        /// Enables or disables pruning of empty directories after filters apply.
        prune_empty_dirs: bool,
        /// Requests `-C` / `--cvs-exclude`; forwarded to the peer as the compact
        /// `C` letter (upstream options.c:3439-3440).
        cvs_exclude: bool,
    }

    /// Enables or disables creation of parent directories implied by the source path.
    #[must_use]
    #[doc(alias = "--implied-dirs")]
    #[doc(alias = "--no-implied-dirs")]
    pub const fn implied_dirs(mut self, implied: bool) -> Self {
        self.implied_dirs = Some(implied);
        self
    }

    /// Sets the `--files-from` source configuration.
    ///
    /// When active, the file list is read from the specified source rather
    /// than from CLI positional arguments. For remote transfers, this affects
    /// how arguments are forwarded to the server process.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:3136-3190` - files_from parsing
    /// - `options.c:3711-3723` - server_options() forwarding
    #[must_use]
    pub fn files_from(mut self, source: super::FilesFromSource) -> Self {
        self.files_from = source;
        self
    }

    /// Enables or disables NUL-delimited mode for `--files-from`.
    ///
    /// When true, the file list uses NUL bytes as delimiters instead of
    /// newlines. This corresponds to `--from0` / `-0`.
    #[must_use]
    pub const fn from0(mut self, value: bool) -> Self {
        self.from0 = value;
        self
    }

    /// Sets the `--files-from` list the caller has read, for a local copy that
    /// runs as sender and `--server` child.
    #[must_use]
    pub fn listed_names(mut self, listed: Option<super::ListedNames>) -> Self {
        self.listed_names = listed;
        self
    }

    /// Sets the open `--files-from` list of a push or a pull. Without it the
    /// transfer opens the path that [`Self::files_from`] names.
    #[must_use]
    pub fn files_from_file(mut self, list: Option<protocol::FilesFromFile>) -> Self {
        self.files_from_file = list;
        self
    }

    /// Marks a local copy whose `--files-from` list was read and names no entry.
    ///
    /// The transfer arguments stay the source argument and the destination. The
    /// source argument is then only the directory the list is relative to, and
    /// nothing below it is transferred.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2893-2898` - the names come from the list alone
    #[must_use]
    pub const fn empty_file_list(mut self, value: bool) -> Self {
        self.empty_file_list = value;
        self
    }
}
