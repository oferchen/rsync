impl<'a> CopyContext<'a> {
    /// Creates a new copy context from the execution mode, options, and
    /// optional event observer. Initialises the bandwidth limiter, filter
    /// program, buffer pool, and deferred-sync strategy.
    pub(super) fn new(
        mode: LocalCopyExecution,
        options: LocalCopyOptions,
        observer: Option<&'a mut dyn LocalCopyRecordHandler>,
        destination_root: PathBuf,
    ) -> Self {
        let limiter = BandwidthLimitComponents::new(options.bandwidth_limit_bytes()).into_limiter();
        let collect_events = options.events_enabled();
        let stop_at_wallclock = options.stop_at();
        let stop_deadline = stop_at_wallclock.map(|deadline| {
            let now = std::time::SystemTime::now();
            match deadline.duration_since(now) {
                Ok(duration) => Instant::now() + duration,
                Err(_) => Instant::now(),
            }
        });
        let filter_program = options.sender_half().filter_program().cloned();
        let receiver_filter_program = options.filter_program().cloned();
        let timeout = options.timeout();

        let buffer_pool = global_buffer_pool();

        let deferred_sync = if options.fsync_enabled() {
            DeferredSync::new(SyncStrategy::Batched(100))
        } else {
            DeferredSync::new(SyncStrategy::None)
        };

        let batch_delta_buf = build_batch_delta_buffer(&options);
        let batch_ndx_codec = build_batch_ndx_codec(&options);
        let batch_flist_writer = build_batch_flist_writer(&options);
        let token_stream = build_token_stream(&options);
        let wire_tally = options.get_wire_totals().map(|totals| {
            let tally = WireTally::new(totals, &options, mode.is_dry_run());
            if token_stream.is_some() {
                tally.with_external_tokens()
            } else {
                tally
            }
        });

        Self {
            mode,
            options,
            hard_links: HardLinkTracker::new(),
            limiter,
            summary: LocalCopySummary::default(),
            events: if collect_events {
                Some(Vec::new())
            } else {
                None
            },
            dir_merge: DirectoryFilterHandles::new(filter_program.as_ref()),
            delete_dir_merge: DirectoryFilterHandles::new(receiver_filter_program.as_ref()),
            delete_filter_chain: RefCell::new(Vec::new()),
            root_listed: false,
            filter_program,
            receiver_filter_program,
            observer,
            deferred_ops: DeferredOperationQueue::default(),
            timeout,
            stop_deadline,
            stop_at: stop_at_wallclock,
            last_progress: Instant::now(),
            metadata_destination_root: Arc::new(::metadata::DestinationRoot::new(
                destination_root.clone(),
            )),
            destination_root,
            source_anchor: None,
            source_roots: fast_io::SourceRoots::new(),
            #[cfg(unix)]
            files_from_base: None,
            #[cfg(unix)]
            held_start: None,
            #[cfg(unix)]
            late_start: None,
            start_dir: StartDir::default(),
            late_start_dirs: HashSet::new(),
            safety_depth_offset: 0,
            use_buffer_pool: true,
            buffer_pool,
            deferred_sync,
            checksum_cache: None,
            destination_metadata_cache: HashMap::new(),
            walk_io_error: false,
            delete_rules_unknown: Cell::new(false),
            unread_source_filter: RefCell::new(None),
            transfer_io_error: false,
            io_error_delete_warning_emitted: false,
            source_read_error: false,
            source_read_events: 0,
            literal_latch: LiteralLatch::default(),
            flist_io_error: false,
            unsupported_operation_skipped: false,
            sender_remove_error: false,
            make_way_error: false,
            xattr_reread_error: false,
            skipped_deletes: 0,
            create_error: false,
            undelivered: HashSet::new(),
            delete_io_error: false,
            multi_source: false,
            cross_source_keep: HashMap::new(),
            cross_source_ready: false,
            swept_directories: HashSet::new(),
            missing_operands: HashSet::new(),
            #[cfg(unix)]
            delete_top_dirs: HashMap::new(),
            #[cfg(unix)]
            delete_created_dirs: HashSet::new(),
            #[cfg(unix)]
            delete_devices: None,
            #[cfg(unix)]
            delete_walk_devices: None,
            #[cfg(unix)]
            delete_pass_replay: None,
            delete_pass_stop: None,
            #[cfg(unix)]
            operands_out_of_list_order: false,
            claimed_destinations: HashSet::new(),
            backup_dir_cache: BackupDirCache::default(),
            verified_parents: HashMap::new(),
            dry_missing_dir: None,
            refused_parents: HashSet::new(),
            root_entered: false,
            #[cfg(windows)]
            resolved_root: None,
            emitted_implied_dirs: HashSet::new(),
            expanded_source_roots: Vec::new(),
            sender_names_rooted: false,
            batch_flist_writer,
            batch_delta_buf,
            batch_delta_entries: Vec::new(),
            batch_delta_sum_head: protocol::wire::SumHead::WHOLE_FILE,
            batch_delta_sum_head_offset: 0,
            batch_delta_iflags_offset: None,
            batch_report_slot: None,
            batch_whole_file_sum: None,
            batch_owner_ids: [Vec::new(), Vec::new()],
            batch_listing_dir: PathBuf::from("."),
            batch_flist_error_dirs: Vec::new(),
            batch_entry_sort_data: Vec::new(),
            batch_cleared_entries: HashSet::new(),
            batch_hlink_first_ndx: HashMap::new(),
            batch_entry_hlink_gnum: Vec::new(),
            batch_pending_entries: Vec::new(),
            batch_pending_acls: Vec::new(),
            batch_xattr_report: None,
            entry_attrs: SourceAttrs::default(),
            batch_traversal_to_ndx: None,
            batch_list_count: 1,
            batch_pending_sublists: Vec::new(),
            batch_list_plan: None,
            batch_current_delta_idx: 0,
            batch_flist_index: 0,
            batch_ndx_codec,
            token_stream,
            wire_tally,
            readdir_buf: Vec::new(),
        }
    }

    /// Reserves additional capacity in the events buffer to avoid
    /// growth-copy reallocations when the entry count is known ahead of time.
    pub(super) fn reserve_event_capacity(&mut self, additional: usize) {
        if let Some(events) = &mut self.events {
            events.reserve(additional);
        }
    }

    /// Records that forward progress was made, resetting the timeout clock.
    pub(in crate::local_copy) fn register_progress(&mut self) {
        self.last_progress = Instant::now();
    }

    /// Returns an error if a shutdown signal has arrived, or if the inactivity
    /// timeout or wall-clock deadline has been exceeded.
    ///
    /// Every entry of the walk passes here before its first change, so this is
    /// also where a stopped run ends between two entries.
    pub(super) fn enforce_timeout(&mut self) -> Result<(), LocalCopyError> {
        self.check_shutdown()?;
        self.enforce_time_limits()
    }

    /// The timeout half of [`Self::enforce_timeout`], for a file whose data is
    /// already complete: a signal that arrives there lets the file land, as
    /// upstream's receiver does within the 400 ms `rsync.c:896 sig_int()`
    /// gives it, and stops the run before the next entry.
    pub(super) fn enforce_time_limits(&self) -> Result<(), LocalCopyError> {
        if let Some(limit) = self.timeout
            && self.last_progress.elapsed() > limit
        {
            return Err(LocalCopyError::timeout(limit));
        }
        if let Some(deadline) = self.stop_deadline
            && Instant::now() >= deadline
        {
            let target = self.stop_at.unwrap_or_else(std::time::SystemTime::now);
            return Err(LocalCopyError::stop_at_reached(target));
        }
        Ok(())
    }

    /// Returns the execution mode (real or dry-run).
    pub(super) const fn mode(&self) -> LocalCopyExecution {
        self.mode
    }

    /// Records that the active plan carries more than one source operand.
    /// Read by [`Self::multi_source`] to switch `--delete-during` to deferred
    /// sweeps, merging per-source keep lists so a sibling source's flist
    /// entries cannot be deleted before they are written.
    pub(super) fn set_multi_source(&mut self, value: bool) {
        self.multi_source = value;
    }

    /// Records that a `--relative` operand lists the destination root itself.
    pub(super) fn set_root_listed(&mut self, value: bool) {
        self.root_listed = value;
    }

    /// Returns `true` when the plan carries multiple sources.
    pub(super) const fn multi_source(&self) -> bool {
        self.multi_source
    }

    /// Installs the cross-source keep map built by the sources orchestrator
    /// and marks cross-source protection ready for this run.
    pub(super) fn set_cross_source_keep(&mut self, map: HashMap<PathBuf, Vec<OsString>>) {
        self.cross_source_keep = map;
        self.cross_source_ready = true;
    }

    /// Whether several operands supply the directory `name` below the
    /// destination root. Not known under `--relative`.
    pub(super) fn is_shared(&self, name: &Path) -> bool {
        self.cross_source_keep
            .contains_key(&self.destination_root().join(name))
    }

    /// Names every other source operand contributes to `destination`, or an
    /// empty slice when no sibling source touches that directory.
    pub(super) fn cross_source_keep_for(&self, destination: &Path) -> &[OsString] {
        self.cross_source_keep
            .get(destination)
            .map_or(&[], Vec::as_slice)
    }

    /// Whether an immediate (`--delete-before` / during) sweep may run for a
    /// directory of a multi-source transfer: the cross-source keep map is in
    /// place, so a sibling operand's entries are protected. Single-source
    /// runs need no protection and always sweep immediately.
    ///
    /// upstream: the merged flist makes every operand's entries visible to
    /// every `delete_in_dir()` call, so upstream never needs this distinction;
    /// oc reads each source directory live and reproduces the shared-flist
    /// invariant via [`Self::cross_source_keep`].
    pub(super) const fn during_sweep_immediate(&self) -> bool {
        !self.multi_source || self.cross_source_ready
    }

    /// Marks `destination` as swept by an immediate delete pass. Returns
    /// `true` on the first call for a directory (the sweep should run) and
    /// `false` on a later operand's revisit (the sweep already ran with the
    /// full cross-source keep set). Single-source runs visit each directory
    /// once, so they skip the bookkeeping entirely.
    pub(super) fn mark_directory_swept(&mut self, destination: &Path) -> bool {
        if !self.multi_source {
            return true;
        }
        self.swept_directories.insert(destination.to_path_buf())
    }

    /// Claims a destination path for the current source operand. Returns
    /// `true` when this run has not yet produced that destination (the entry
    /// should be processed) and `false` when an earlier operand already
    /// claimed it - upstream's merged-flist dedup keeps the FIRST operand's
    /// entry (flist.c:3710-3728), so the later duplicate is skipped silently.
    /// Only multi-source runs can collide, so single-source runs skip the
    /// bookkeeping.
    pub(super) fn claim_destination(&mut self, destination: &Path) -> bool {
        if !self.multi_source {
            return true;
        }
        self.claimed_destinations.insert(destination.to_path_buf())
    }

    /// Whether a directory at the name of a file may be one that an earlier
    /// operand has just filled. The scan behind [`Self::claim_destination`]
    /// reads the operands without --relative and without following symlinks,
    /// so it does not see that `f/./x d/./x`, or a symlink `x` under
    /// --copy-links, --copy-dirlinks or --copy-unsafe-links, supplies a
    /// directory. Clearing it would lose what was copied, so the file is
    /// skipped. That skip is silent where rsync reports the file or replaces
    /// the directory; the rest of #9201 is to ask the operands instead.
    pub(super) fn may_clear_another_operands_directory(&self) -> bool {
        self.multi_source
            && (self.sender_options().relative_paths_enabled()
                || self.copy_links_enabled()
                || self.copy_dirlinks_enabled()
                || self.copy_unsafe_links_enabled())
    }

    /// Returns a reference to the full set of copy options.
    pub(super) const fn options(&self) -> &LocalCopyOptions {
        &self.options
    }

    /// The option set the sender half reads.
    ///
    /// upstream: pipe.c:144-149 local_child() applies `-M` to the receiver only.
    pub(super) fn sender_options(&self) -> &LocalCopyOptions {
        self.options.sender_half()
    }

    /// Returns whether `--one-file-system` (`-x`) is enabled.
    pub(super) const fn one_file_system_enabled(&self) -> bool {
        self.options.one_file_system_enabled()
    }

    /// Records a hard-link source if `--hard-links` is enabled.
    pub(super) fn record_hard_link(&mut self, metadata: &fs::Metadata, destination: &Path) {
        if self.options.hard_links_enabled() {
            self.hard_links.record(metadata, destination);
        }
    }

    /// Records a hard-link source with its path so platforms without
    /// inode fields in `fs::Metadata` (Windows) can query file identity.
    pub(super) fn record_hard_link_for_path(
        &mut self,
        source: &Path,
        metadata: &fs::Metadata,
        destination: &Path,
    ) {
        if self.options.hard_links_enabled() {
            self.hard_links
                .record_for_path(source, metadata, destination);
        }
    }

    /// Returns the existing hard-link target for a file, if one was previously
    /// recorded with the same inode/device.
    pub(super) fn existing_hard_link_target(&self, metadata: &fs::Metadata) -> Option<PathBuf> {
        if self.options.hard_links_enabled() {
            self.hard_links.existing_target(metadata)
        } else {
            None
        }
    }

    /// Returns the existing hard-link target for `source`, if one was
    /// previously recorded with the same volume/inode identity.
    pub(super) fn existing_hard_link_target_for_path(
        &self,
        source: &Path,
        metadata: &fs::Metadata,
    ) -> Option<PathBuf> {
        if self.options.hard_links_enabled() {
            self.hard_links.existing_target_for_path(source, metadata)
        } else {
            None
        }
    }

    /// Registers a hardlink-cohort leader keyed by the reference file the
    /// destination is being linked to. Returns `true` the first time a given
    /// reference is seen (this destination is the cohort leader) and `false`
    /// for subsequent followers that share the same inode.
    ///
    /// Used to make per-inode metadata writes (e.g. NTFS DACL writes via
    /// `SetNamedSecurityInfoW`) O(1) per cohort instead of O(N) per follower.
    ///
    /// upstream: hlink.c:307 `hard_link_check()` returns 1 for followers so
    /// generator.c:2384 exits before `set_file_attrs()` and therefore never
    /// calls `set_acl()` on a follower alias.
    #[cfg(all(any(unix, windows), feature = "acl"))]
    pub(super) fn register_acl_cohort_leader(&mut self, reference: &Path) -> bool {
        self.hard_links.register_acl_cohort_leader(reference)
    }

    /// Returns whether `--delay-updates` is enabled.
    pub(super) const fn delay_updates_enabled(&self) -> bool {
        self.options.delay_updates_enabled()
    }

    /// Returns whether `--delay-symlinks` is enabled.
    pub(super) const fn delay_symlinks_enabled(&self) -> bool {
        self.options.delay_symlinks_enabled()
    }

    /// Queues a symlink to be created after regular files and delayed updates.
    pub(super) fn push_deferred_symlink(
        &mut self,
        symlink: crate::local_copy::context::DeferredSymlink,
    ) {
        self.deferred_ops.symlinks.push(symlink);
    }

    /// Returns whether a bandwidth limiter is active.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    pub(in crate::local_copy) const fn has_bandwidth_limiter(&self) -> bool {
        self.limiter.is_some()
    }

    /// Records the identity of the directory `root`, the anchor of an operand.
    /// A later open, scan or removal beneath a `root` that has become another
    /// directory is refused; the first identity recorded for a path stays.
    ///
    /// upstream: `flist.c:291-313` `remember_sender_source_arg()`.
    pub(in crate::local_copy) fn remember_source_anchor(&self, root: &Path) {
        #[cfg(unix)]
        if let Ok(metadata) = fs::metadata(root)
            && metadata.is_dir()
        {
            use std::os::unix::fs::MetadataExt;
            // An anchor that cannot be held keeps the unpinned confined open.
            let _ = self
                .source_roots
                .remember_operand(root, true, metadata.dev(), metadata.ino());
        }
        #[cfg(not(unix))]
        let _ = root;
    }

    /// Sets the source-tree confinement anchor for the operand about to be
    /// walked.
    ///
    /// upstream: `sender.c:769-783` - the sender's content opens are
    /// confined beneath the transfer root, which is per source argument.
    pub(in crate::local_copy) fn set_source_anchor(&mut self, anchor: Option<PathBuf>) {
        if let Some(root) = anchor.as_deref() {
            self.remember_source_anchor(root);
            // upstream: flist.c:3006-3014 - the operand is entered here, so a
            // removal acts in it even when no content was opened before it.
            #[cfg(unix)]
            if self.remove_source_files_enabled() {
                let _ = self.source_roots.held_root(root);
            }
        }
        for program in self
            .filter_program
            .iter_mut()
            .chain(self.receiver_filter_program.iter_mut())
        {
            let sender_dir = anchor.as_deref().unwrap_or(Path::new("."));
            program.set_abs_roots(
                current_dir_abs_root(sender_dir),
                current_dir_abs_root(&self.destination_root),
            );
        }
        self.source_anchor = anchor;
    }
    /// Opens `path` beneath the pinned anchor that holds it, or `None` when no
    /// recorded anchor prefixes it.
    ///
    /// upstream: `sender.c:772` opens through
    /// `open_sender_source_path()`, and `flist.c:337-338` refuses a root whose
    /// identity changed since the scan with `ELOOP`.
    pub(in crate::local_copy) fn open_beneath_pinned_anchor(
        &self,
        path: &Path,
    ) -> Option<io::Result<fs::File>> {
        self.source_roots.open(path, self.open_noatime_enabled())
    }

    /// The error a scan of `path` must fail with because the pinned anchor
    /// holding it no longer has the identity recorded for it.
    ///
    /// upstream: `flist.c:334-338` `sender_source_root_fd_for()`
    /// refuses a changed root with `ELOOP`. Only source arguments are recorded
    /// there (`flist.c:3065`, `!use_ff_fd`): a `--files-from` directory is
    /// opened through the ownership walk whatever it was when it was listed
    /// (`flist.c:2346-2349`).
    pub(in crate::local_copy) fn pinned_anchor_error(&self, path: &Path) -> Option<io::Error> {
        #[cfg(unix)]
        if self.files_from_base().is_some() {
            return None;
        }
        self.source_roots.held_root(path)?.err()
    }

    /// Enters the directory that the names of the operand `source` start at.
    ///
    /// Its files are removed from there. Their own directory is no starting
    /// point, as the name can lead to it through a symlink that leaves the
    /// source.
    ///
    /// upstream: `flist.c:2951-2965`, `:3006-3014`.
    #[cfg(unix)]
    pub(in crate::local_copy) fn enter_start_dir(&mut self, source: &SourceSpec) {
        let listed = self.filesfrom_owner_walk_active();
        let path = source
            .dot_dir_anchor()
            .or_else(|| (!source.path().is_absolute()).then(|| PathBuf::from(".")))
            .filter(|_| {
                self.remove_source_files_enabled()
                    && (listed || self.options.sender_half().relative_paths_enabled())
            });
        if self.start_dir.0.as_deref() == path.as_deref() {
            return;
        }
        self.start_dir = StartDir(path.map(Arc::from));
        // `set_files_from_base()` holds the directory of a list.
        self.held_start = self
            .start_dir
            .0
            .as_ref()
            .filter(|_| !listed)
            .map(|path| HeldStart::enter(path, false));
    }

    /// The current operand's state, for an entry finished after the walk.
    pub(in crate::local_copy) fn operand_state(&mut self) -> OperandState {
        OperandState {
            source_anchor: self.source_anchor.clone(),
            #[cfg(unix)]
            files_from_base: self
                .files_from_base()
                .map(|base| base.path().to_path_buf()),
            start_dir: self.late_start_dir(),
            sender_names_rooted: self.sender_names_rooted,
        }
    }

    /// Makes the operand of an entry finished after the walk the current one.
    ///
    /// # Errors
    ///
    /// The `--files-from` directory of the operand cannot be opened again.
    pub(in crate::local_copy) fn restore_operand(
        &mut self,
        operand: OperandState,
    ) -> Result<(), LocalCopyError> {
        if self.source_anchor != operand.source_anchor {
            self.set_source_anchor(operand.source_anchor);
        }
        if self.start_dir.0 != operand.start_dir.0 {
            self.start_dir = operand.start_dir;
            // `source_removal_parent()` enters it when a source is removed.
            #[cfg(unix)]
            {
                self.held_start = None;
            }
        }
        self.sender_names_rooted = operand.sender_names_rooted;
        #[cfg(unix)]
        self.hold_files_from_base(operand.files_from_base)?;
        Ok(())
    }

    /// Where the names of the current operand start.
    pub(in crate::local_copy) fn start_dir(&self) -> StartDir {
        self.start_dir.clone()
    }

    /// The name `source` has in the file list. `record_path` lacks the leading
    /// slash that an absolute `--relative` name keeps.
    ///
    /// upstream: `flist.c:2964-2965`.
    pub(in crate::local_copy) fn listed_name<'p>(
        &self,
        source: &'p Path,
        start: &StartDir,
        record_path: Option<&'p Path>,
    ) -> &'p Path {
        let absolute = start.0.is_none()
            && source.is_absolute()
            && self.options.sender_half().relative_paths_enabled();
        record_path.filter(|_| !absolute).unwrap_or(source)
    }

    /// The start directory of the current operand, to be stored with a removal
    /// at the end of the run. Each distinct path is stored once.
    pub(in crate::local_copy) fn late_start_dir(&mut self) -> StartDir {
        let Some(path) = &self.start_dir.0 else {
            return StartDir::default();
        };
        if let Some(known) = self.late_start_dirs.get(path) {
            return StartDir(Some(Arc::clone(known)));
        }
        self.late_start_dirs.insert(Arc::clone(path));
        self.start_dir.clone()
    }

    /// The directory and leaf name to remove `source` by. `start` is the start
    /// directory of its own operand, which need not be the current one; a
    /// directory that is no longer held is entered again.
    ///
    /// upstream: `flist.c:678-719` `change_pathname()`, and
    /// `sender.c:86-207` `secure_sender_parent_fd()`.
    #[cfg(unix)]
    pub(in crate::local_copy) fn source_removal_parent(
        &mut self,
        source: &Path,
        start: &StartDir,
    ) -> Result<(std::os::fd::OwnedFd, OsString), RemovalParentError> {
        use std::os::fd::AsFd;
        if let Some(path) = &start.0 {
            if let Some(base) = self.files_from_base().filter(|base| base.path() == &**path) {
                return Ok(base.parent_of(source)?);
            }
            let change_dir = |error| RemovalParentError::ChangeDir(Arc::clone(path), error);
            if self.start_dir.0.as_ref() == Some(path)
                && let Some(held) = &self.held_start
            {
                let held = held.as_ref().map_err(|error| {
                    change_dir(
                        error
                            .raw_os_error()
                            .map_or_else(|| error.kind().into(), io::Error::from_raw_os_error),
                    )
                })?;
                return Ok(held.parent_of(source)?);
            }
            // Forgotten when it cannot be entered, so the next file tries again.
            let late = match self.late_start.take() {
                Some(late) if late.path == *path => late,
                _ => HeldStart::enter(path, self.filesfrom_owner_walk_active())
                    .map_err(change_dir)?,
            };
            let parent = late.parent_of(source);
            self.late_start = Some(late);
            return Ok(parent?);
        }
        if !self.options.sender_half().relative_paths_enabled()
            && let Some(held) = self.source_roots.held_root(source)
        {
            let held = held?;
            return Ok(fast_io::source_parent_beneath(
                held.anchor.as_fd(),
                &held.relative,
            )?);
        }
        if source.is_absolute() {
            return Ok(fast_io::absolute_source_parent(source)?);
        }
        Ok(fast_io::EnteredDir::enter(Path::new("."))?.parent_of(source)?)
    }

    /// Returns the source-tree confinement anchor for the current operand.
    pub(in crate::local_copy) fn source_anchor(&self) -> Option<&Path> {
        self.source_anchor.as_deref()
    }

    /// Whether `--files-from` entries resolve through the ownership walk.
    ///
    /// That is a non-daemon sender with `files_from` set and none of
    /// `--copy-unsafe-links`, `--copy-dirlinks`, `--insecure-links` or
    /// `--copy-links`; each of those restores the path-following sender.
    ///
    /// upstream: `syscall.c:168-173` `filesfrom_owner_walk_active()`.
    #[cfg(unix)]
    fn filesfrom_owner_walk_active(&self) -> bool {
        self.options.sender_half().files_from_enabled()
            && !self.follow_source_symlinks()
            && !fast_io::confinement::session_optout_allowed()
    }

    /// Holds the `--files-from` base for the operand about to be walked.
    ///
    /// The base is the part of the operand before its `/./` marker - the
    /// directory upstream's sender `chdir`s into before it reads the list.
    /// Failing to open it fails the operand rather than degrading to the
    /// path-following resolver the walk exists to replace.
    #[cfg(unix)]
    pub(in crate::local_copy) fn set_files_from_base(
        &mut self,
        source: &SourceSpec,
    ) -> Result<(), LocalCopyError> {
        let anchor = self
            .filesfrom_owner_walk_active()
            .then(|| source.dot_dir_anchor())
            .flatten();
        self.hold_files_from_base(anchor)
    }

    /// Holds the directory `anchor`, unless it is already held.
    #[cfg(unix)]
    fn hold_files_from_base(&mut self, anchor: Option<PathBuf>) -> Result<(), LocalCopyError> {
        let Some(anchor) = anchor else {
            self.files_from_base = None;
            return Ok(());
        };
        if self
            .files_from_base
            .as_ref()
            .is_some_and(|base| base.path() == anchor)
        {
            return Ok(());
        }
        self.files_from_base = None;
        let base = fast_io::FilesFromBase::open(&anchor)
            .map_err(|error| LocalCopyError::io("change directory", anchor, error))?;
        self.files_from_base = Some(base);
        Ok(())
    }

    /// Non-Unix: upstream's walk needs `openat`/`O_NOFOLLOW`, and without them
    /// `filesfrom_link_stat()` degrades to the plain `link_stat()`
    /// (`flist.c:452-454`).
    #[cfg(not(unix))]
    pub(in crate::local_copy) fn set_files_from_base(
        &mut self,
        _source: &SourceSpec,
    ) -> Result<(), LocalCopyError> {
        Ok(())
    }

    /// The held `--files-from` base, while the ownership walk is active.
    #[cfg(unix)]
    pub(in crate::local_copy) fn files_from_base(&self) -> Option<&fast_io::FilesFromBase> {
        self.files_from_base.as_ref()
    }

    /// Returns the root destination directory for the transfer.
    ///
    /// Also the confinement anchor for the temp -> final commit rename; see
    /// `DestinationWriteGuard::new_confined`.
    pub(in crate::local_copy) fn destination_root(&self) -> &Path {
        &self.destination_root
    }

    /// Records that the destination itself was entered as a directory.
    ///
    /// Windows pins no root, so a symlink is resolved here, once, as
    /// `change_dir()` resolves it. A later lookup would follow a link that was
    /// planted during the run. The path is used for the commit only, never in
    /// a message.
    ///
    /// # Errors
    ///
    /// The root is a symlink that cannot be resolved.
    pub(in crate::local_copy) fn mark_root_entered(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        {
            // `lstat` of `dest/` or `dest/.` may answer for the target, but the
            // commit opens `dest`, the parent of a file in it.
            let root = self.destination_root.components().as_path();
            if fs::symlink_metadata(root)?.is_symlink() {
                self.resolved_root = Some(fs::canonicalize(root)?);
            }
        }
        self.root_entered = true;
        Ok(())
    }

    /// Lets `guard` commit a file directly below an entered, symlinked root.
    /// On Unix the confined rename resolves the root by itself.
    pub(in crate::local_copy) fn anchor_commit(&self, guard: &mut DestinationWriteGuard) {
        #[cfg(windows)]
        if let Some(resolved) = &self.resolved_root {
            guard.resolve_parent(&self.destination_root, resolved);
        }
        #[cfg(not(windows))]
        let _ = guard;
    }

    /// The destination, once it was entered as a directory; see
    /// `follow_transfer_root()`.
    pub(in crate::local_copy) fn entered_root(&self) -> Option<&Path> {
        self.root_entered.then_some(self.destination_root.as_path())
    }

    /// Finalization template:
    /// 1. Register newly created path.
    /// 2. Apply POSIX/stat metadata.
    /// 3. Conditionally sync xattrs/ACLs (Strategy-style via feature flags).
    /// 4. Record as hard-link source and remove the original if requested.
    pub(super) fn apply_metadata_and_finalize(
        &mut self,
        destination: &Path,
        params: FinalizeMetadataParams<'_>,
    ) -> Result<(), LocalCopyError> {
        let FinalizeMetadataParams {
            metadata,
            metadata_options,
            mode,
            path_context,
            pre_transfer_meta,
            source_attrs,
            start_dir,
            verify_failed,
            #[cfg(unix)]
            file,
            #[cfg(all(unix, feature = "xattr"))]
            preserve_xattrs,
            #[cfg(all(any(unix, windows), feature = "acl"))]
            preserve_acls,
        } = params;
        let source_attrs = source_attrs.unwrap_or_else(|| self.take_entry_attrs());
        let start_dir = start_dir.unwrap_or_else(|| self.start_dir.clone());
        let opened = source_attrs.opened;
        // upstream: rsync.c:941-942 finish_transfer() - without `ok_to_set_time`
        // the flags are ATTRS_SKIP_MTIME | ATTRS_SKIP_ATIME | ATTRS_SKIP_CRTIME.
        let metadata_options = if verify_failed {
            metadata_options
                .preserve_times(false)
                .preserve_atimes(false)
                .preserve_crtimes(false)
        } else {
            metadata_options
        };
        #[cfg(not(unix))]
        let _ = pre_transfer_meta;

        let MetadataPathContext {
            source,
            relative,
            file_type,
            destination_previously_existed,
        } = path_context;

        self.register_created_path(
            destination,
            CreatedEntryKind::File,
            destination_previously_existed,
        );

        // upstream: receiver.c:1350 - when `-p`/`--chmod` are off, the
        // receiver rewrites `file->mode` via `dest_mode()` BEFORE the
        // transfer; `set_file_attrs()` then chmods the freshly-renamed
        // temp file to that mode. Reproduce that chmod here so a re-
        // transferred regular file holds its pre-transfer permission bits
        // and a new regular file lands at `source_mode & dflt_perms`. A
        // `--chmod` without `--perms` rides this call too (the tweak feeds
        // the exists split, per flist.c:2039-2040 + rsync.c:469-491); only
        // `-p` short-circuits, since that path owns the chmod outright.
        // upstream: rsync.c:967-975 finish_transfer() runs set_file_attrs() in
        // the receiver; its first refused step ends it (`goto cleanup`), so
        // the steps below share one result.
        #[cfg(unix)]
        let attrs = (|| {
            use std::os::fd::AsFd;

            ::metadata::apply_dest_mode_pre_transfer(
                destination,
                metadata,
                &metadata_options,
                pre_transfer_meta,
                file,
            )?;

            // Use fd-based metadata operations when the open file is available (Unix).
            // Stat the destination first to skip redundant chown/chmod/utimensat
            // when values already match - upstream rsync.c:set_file_attrs() does the
            // same comparison before calling chown/chmod.
            {
                let existing = ::metadata::written_file_metadata(destination, file);
                if let Some(file) = file {
                    if let Ok(existing) = existing {
                        ::metadata::apply_file_metadata_with_fd_if_changed(
                            destination,
                            metadata,
                            &existing,
                            &metadata_options,
                            file,
                        )
                    } else {
                        ::metadata::apply_file_metadata_with_fd(
                            destination,
                            metadata,
                            &metadata_options,
                            file.as_fd(),
                        )
                    }
                } else if let Ok(existing) = existing {
                    // Mirror the fd branch: hand the chain the destination's
                    // current stat. The `--chmod` dest_mode() composition (which
                    // `apply_dest_mode_pre_transfer` above already stamped) then
                    // takes its exists arm and keeps those bits, where a `None`
                    // would re-run the fresh-destination arm against a
                    // pre-existing file.
                    ::metadata::apply_file_metadata_if_changed(
                        destination,
                        metadata,
                        &existing,
                        &metadata_options,
                    )
                } else {
                    apply_file_metadata_with_options(destination, metadata, &metadata_options)
                }
            }
        })();
        #[cfg(not(unix))]
        let attrs = apply_file_metadata_with_options(destination, metadata, &metadata_options);
        self.settle_set_file_attrs("receiver", attrs)?;

        #[cfg(all(unix, feature = "xattr"))]
        {
            sync_xattrs_if_requested(
                preserve_xattrs,
                mode,
                source_attrs.xattrs.as_ref(),
                destination,
                true,
                self.receiver_filter_program.as_ref(),
                Some(self.destination_root()),
                self.options.am_root_level(),
            )?;

            // Sync NFSv4 ACLs separately (stored in system.nfs4_acl xattr)
            sync_nfsv4_acls_if_requested(
                self.options.preserve_nfsv4_acls(),
                mode,
                source,
                destination,
                true,
            )?;
        }

        #[cfg(all(any(unix, windows), feature = "acl"))]
        {
            apply_source_acls_if_requested(
                preserve_acls,
                self.options.fake_super_sides(),
                mode,
                source,
                &source_attrs,
                destination,
                true,
                Some(self.destination_root()),
            )?;
        }

        #[cfg(not(any(all(unix, feature = "xattr"), all(any(unix, windows), feature = "acl"))))]
        let _ = (mode, source_attrs);

        // upstream: xattrs.c:set_stat_xattr() reads the *source* stat via
        // x_lstat() (get_stat_xattr layered over lstat), so a placeholder that
        // already carries a `user.rsync.%stat` xattr forwards those recorded
        // uid/gid/mode/rdev instead of the placeholder's own on-disk values.
        // `set_owner_like` only saw the placeholder's `fs::Metadata`, so rewrite
        // the destination xattr here from the effective source stat.
        #[cfg(all(unix, feature = "xattr"))]
        store_effective_fake_super_if_requested(
            &metadata_options,
            self.options.sender_half().fake_super_enabled(),
            source,
            destination,
            metadata,
        )?;

        self.record_hard_link_for_path(source, metadata, destination);
        // upstream: receiver.c:1505-1510 - only `recv_ok == 1` sends the success
        // message that lets the sender remove its file. The second pass still
        // reads the source of an update that failed its check.
        if !verify_failed {
            remove_opened_source_if_requested(
                self,
                source,
                destination,
                metadata,
                opened,
                &start_dir,
                relative,
                file_type,
            )?;
        }

        // Register file for deferred sync (runtime-selected via fsync_enabled)
        self.deferred_sync
            .register(destination.to_path_buf())
            .map_err(|error| LocalCopyError::io("register deferred sync", destination, error))?;
        self.deferred_sync.flush_if_threshold().map_err(|error| {
            LocalCopyError::io("flush deferred sync threshold", PathBuf::new(), error)
        })?;

        Ok(())
    }

    /// Returns the configured `--link-dest` / `--copy-dest` / `--compare-dest`
    /// reference directories.
    pub(super) fn reference_directories(&self) -> &[ReferenceDirectory] {
        self.options.reference_directories()
    }

    /// Sets the checksum cache for the current directory.
    ///
    /// The cache should be populated via parallel checksum prefetching
    /// before processing files in the directory.
    pub(super) fn set_checksum_cache(&mut self, cache: super::executor::ChecksumCache) {
        self.checksum_cache = Some(cache);
    }

    /// Looks up a source path in the checksum cache.
    ///
    /// Returns `Some(true)` if checksums match (skip copy), `Some(false)` if
    /// checksums differ (need copy), or `None` if not in cache.
    pub(super) fn lookup_checksum(&self, source: &Path) -> Option<bool> {
        self.checksum_cache
            .as_ref()
            .and_then(|cache| cache.lookup(source))
    }

    /// Stores destination `lstat` metadata gathered during checksum-mode
    /// prefetch so `copy_file` can reuse it instead of re-lstat'ing.
    pub(super) fn set_destination_metadata_cache(
        &mut self,
        cache: HashMap<PathBuf, fast_io::EntryMetadata>,
    ) {
        self.destination_metadata_cache = cache;
    }

    /// Removes and returns the cached destination `lstat` metadata for `dest`,
    /// if the checksum-mode prefetch recorded it. Returns `None` when absent
    /// (non-checksum mode, a non-regular destination, or already consumed), in
    /// which case the caller performs its own `lstat`.
    pub(super) fn take_cached_destination_metadata(
        &mut self,
        dest: &Path,
    ) -> Option<fast_io::EntryMetadata> {
        self.destination_metadata_cache.remove(dest)
    }

    /// Borrows the reusable readdir buffer and the anchor the directory scan
    /// resolves beneath, if any.
    ///
    /// Callers should `clear()` the buffer before filling it. The Vec's heap
    /// capacity persists across calls, eliminating per-directory allocations
    /// during recursive traversal.
    ///
    /// The scan needs both at once, and taking them through separate accessors
    /// would borrow `self` mutably and immutably in one call. Handing back
    /// disjoint field borrows keeps the anchor allocation-free on the recursive
    /// traversal path, where copying it would cost one `PathBuf` per directory
    /// visited.
    ///
    /// The anchor is withheld under a symlink-following mode, on the same rule
    /// [`follow_source_symlinks`] applies to the content open: `-k` exists to
    /// follow a symlinked *parent*, and the scan resolves exactly those parents,
    /// so confining it would refuse the traversal the operator asked for.
    ///
    /// `--insecure-links` withholds it too: upstream picks the legacy
    /// `opendir()` whenever `symlink_optout_allowed()` holds
    /// (`flist.c:2410-2412`, `syscall.c:158-163`).
    ///
    /// [`follow_source_symlinks`]: Self::follow_source_symlinks
    /// A `--files-from` scan takes the ownership walk ahead of the anchor, as
    /// upstream's `secure_opendir()` tests `filesfrom_owner_walk_active()`
    /// first (`flist.c:2346-2349`).
    pub(super) fn readdir_buf_with_confined_anchor(
        &mut self,
    ) -> (&mut Vec<(OsString, PathBuf)>, ScanRoot<'_>) {
        #[cfg(unix)]
        if let Some(base) = self.files_from_base.as_ref() {
            return (&mut self.readdir_buf, ScanRoot::FilesFrom(base));
        }
        let confine =
            !self.follow_source_symlinks() && !fast_io::confinement::session_optout_allowed();
        let root = match confine.then_some(self.source_anchor.as_deref()).flatten() {
            Some(anchor) => ScanRoot::Beneath(anchor),
            None => ScanRoot::Unconfined,
        };
        (&mut self.readdir_buf, root)
    }

    /// Clears the checksum cache to free memory after directory processing.
    pub(super) fn clear_checksum_cache(&mut self) {
        if let Some(ref mut cache) = self.checksum_cache {
            cache.clear();
        }
        self.destination_metadata_cache.clear();
    }

    /// Returns the configured delete timing (before, during, after, or delay).
    pub(super) const fn delete_timing(&self) -> Option<DeleteTiming> {
        self.options.delete_timing()
    }

    /// Returns the `--min-size` limit, if set.
    pub(super) const fn min_file_size_limit(&self) -> Option<u64> {
        self.options.min_file_size_limit()
    }

    /// Returns the `--max-size` limit, if set.
    pub(super) const fn max_file_size_limit(&self) -> Option<u64> {
        self.options.max_file_size_limit()
    }

    /// Returns an Arc reference to the shared buffer pool.
    ///
    /// The Arc is returned so that `BufferGuard` can hold an owned reference,
    /// avoiding borrow checker issues when the context is mutably borrowed.
    pub(super) fn buffer_pool(&self) -> Arc<BufferPool> {
        Arc::clone(&self.buffer_pool)
    }

    /// Returns whether the buffer pool should be used for I/O operations.
    pub(super) const fn use_buffer_pool(&self) -> bool {
        self.use_buffer_pool
    }

    /// Flushes all pending sync operations.
    pub(super) fn flush_deferred_syncs(&mut self) -> Result<(), LocalCopyError> {
        self.deferred_sync
            .flush()
            .map_err(|error| LocalCopyError::io("flush syncs", PathBuf::new(), error))
    }

    /// Records a general I/O error found while walking the source.
    ///
    /// Without `--ignore-errors` it suppresses every later delete pass.
    pub(super) fn record_io_error(&mut self) {
        self.walk_io_error = true;
        self.note_batch_flist_error();
    }

    /// Records a general I/O error the receiving side raised on the
    /// destination (a directory chmod), which suppresses deletes like a walk
    /// error but is not part of the sender's file-list `io_error`.
    ///
    /// upstream: generator.c:2344-2350 sets the generator's own `io_error`;
    /// the sender never sees it, so a batch does not carry it.
    #[cfg(unix)]
    pub(super) fn record_generator_io_error(&mut self) {
        self.walk_io_error = true;
    }

    /// Records a destination directory the delete pass could not list. Like
    /// a walk error it suppresses every later delete pass.
    ///
    /// upstream: flist.c:2453-2462 send_directory() sets the generator's
    /// `io_error |= IOERR_GENERAL` when the delete pass's get_dirlist() fails.
    pub(super) fn record_delete_listing_error(&mut self) {
        self.walk_io_error = true;
    }

    /// Records a filter file of the delete pass that could not be read. It
    /// stops every later delete pass; the copy goes on.
    pub(super) fn record_unknown_delete_rules(&mut self) {
        self.delete_rules_unknown.set(true);
    }

    /// Notes a filter file of a source that a scan passed over. It stops every
    /// later delete pass, the first of which reports the file.
    pub(super) fn note_unread_source_filter(&self, error: LocalCopyError) {
        self.delete_rules_unknown.set(true);
        self.unread_source_filter.borrow_mut().get_or_insert(error);
    }

    /// Records a general I/O error raised while sending an already-listed
    /// entry. Without `--ignore-errors` it suppresses only the
    /// `--delete-after` pass.
    pub(super) fn record_transfer_io_error(&mut self) {
        self.transfer_io_error = true;
    }

    /// Records that a source entry was dropped from the file list after its
    /// diagnostic was printed (an untranscodable `--iconv` name or an
    /// unfollowable `--copy-links` referent).
    ///
    /// Also suppresses deletions like any other general I/O error, matching
    /// upstream where `io_error |= IOERR_GENERAL` gates the delete pass.
    /// upstream: flist.c:2090-2092 send_file_name() and flist.c:1755-1758 make_file()
    /// set io_error |= IOERR_GENERAL.
    pub(super) fn record_flist_io_error(&mut self) {
        self.flist_io_error = true;
        self.walk_io_error = true;
        self.note_batch_flist_error();
    }

    /// Reports whether any source entry was dropped from the file list, so the
    /// transfer can finish with exit code 23 (`RERR_PARTIAL`).
    pub(super) const fn flist_io_error_occurred(&self) -> bool {
        self.flist_io_error
    }

    /// Reports whether any entry was skipped because its creation is
    /// unsupported on this platform without privilege (a Windows unprivileged
    /// file symlink), so the transfer can finish with exit code 23
    /// (`RERR_PARTIAL`) even though every other entry was copied.
    pub(super) const fn unsupported_operation_skipped(&self) -> bool {
        self.unsupported_operation_skipped
    }

    /// Records that a `--remove-source-files` source could not be removed - it
    /// was refused by a safety guard (changed since it was copied, or it is the
    /// same inode as the destination) or its unlink failed. The run continues
    /// but finishes `RERR_PARTIAL` (exit 23).
    ///
    /// upstream: `sender.c:successful_send()` sets `got_xfer_error` via
    /// `FERROR_XFER` and returns without aborting; `cleanup.c:236-237` then
    /// exits `RERR_PARTIAL`.
    pub(super) fn record_sender_remove_error(&mut self) {
        self.sender_remove_error = true;
    }

    /// Reports whether any `--remove-source-files` removal was refused or
    /// failed, so the transfer can finish with exit code 23 (`RERR_PARTIAL`)
    /// even though every other entry was copied.
    pub(super) const fn sender_remove_error_occurred(&self) -> bool {
        self.sender_remove_error
    }

    /// Records that a directory obstacle survived the `rmdir` that had to make
    /// way for an incoming regular file, symlink, or special. The entry is
    /// skipped, the rest of the transfer continues, and the run finishes
    /// `RERR_PARTIAL` (23).
    ///
    /// upstream: `delete.c:394-396` emits `could not make way for %s %s` at
    /// `FERROR_XFER`, `log.c:606-607` sets `got_xfer_error`, and
    /// `cleanup.c:236-237` lifts a zero exit to `RERR_PARTIAL`.
    pub(crate) fn record_make_way_error(&mut self) {
        self.make_way_error = true;
    }

    /// Reports whether any obstacle removal was refused, so the transfer can
    /// finish with exit code 23 (`RERR_PARTIAL`) even though every other entry
    /// was copied.
    pub(super) const fn make_way_error_occurred(&self) -> bool {
        self.make_way_error
    }

    /// Records that a requested abbreviated xattr value could not be re-read
    /// and went out empty; the run finishes `RERR_PARTIAL` (exit 23).
    ///
    /// upstream: `xattrs.c:693-694` prints `failed to re-read xattr` at
    /// `FERROR_XFER`, which sets `got_xfer_error` (`log.c:606-607`).
    #[cfg(all(unix, feature = "xattr"))]
    pub(crate) fn record_xattr_reread_error(&mut self) {
        self.xattr_reread_error = true;
    }

    /// Reports whether any requested xattr value could not be re-read.
    pub(super) const fn xattr_reread_error_occurred(&self) -> bool {
        self.xattr_reread_error
    }
    /// Adds deletions `--max-delete` refused to the run's tally.
    ///
    /// upstream: `delete.c:307-308` - `skipped_deletes++` for every capped
    /// entry, whether a delete-pass victim or a make-room obstacle's child.
    pub(crate) const fn record_skipped_deletes(&mut self, skipped: u64) {
        self.skipped_deletes = self.skipped_deletes.saturating_add(skipped);
    }
    /// The deletions `--max-delete` refused across the run.
    pub(super) const fn skipped_deletes(&self) -> u64 {
        self.skipped_deletes
    }

    /// Records an `FERROR_XFER` failure of one entry - an `atomic_create()`
    /// or a `set_file_attrs()` step. The rest of the transfer continues and
    /// the run finishes `RERR_PARTIAL` (23).
    ///
    /// upstream: `generator.c:2972-2999` and `hlink.c:500` report the failure
    /// at `FERROR_XFER`, which sets `got_xfer_error` (`log.c:606-607`).
    pub(crate) fn record_create_error(&mut self) {
        self.create_error = true;
    }

    /// Records that `destination` does not hold the contents of its source, so
    /// that [`remove_opened_source_if_requested`] keeps the source.
    pub(crate) fn note_undelivered(&mut self, destination: &Path) {
        self.undelivered.insert(destination.to_path_buf());
    }

    /// Extends [`Self::note_undelivered`] from `leader` to `destination`, a hard
    /// link of it.
    pub(crate) fn share_undelivered(&mut self, leader: &Path, destination: &Path) {
        if self.is_undelivered(leader) {
            self.note_undelivered(destination);
        }
    }

    /// Reports whether `destination` was passed to [`Self::note_undelivered`].
    pub(crate) fn is_undelivered(&self, destination: &Path) -> bool {
        self.undelivered.contains(destination)
    }

    /// Reports whether any entry could not be created.
    pub(super) const fn create_error_occurred(&self) -> bool {
        self.create_error
    }

    /// Settles one entry's `set_file_attrs()` result the way upstream does.
    ///
    /// A refused chown, chgrp, utimes or chmod is one `FERROR_XFER` line for
    /// this entry, tagged with `role` (upstream's `who_am_i()` at the call
    /// site): the run goes on and finishes `RERR_PARTIAL` (23). Any other
    /// failure still stops the copy.
    ///
    /// upstream: rsync.c:697-700 (chown/chgrp), rsync.c:812-813 (times) and
    /// rsync.c:845-848 (chmod) - `rsyserr(FERROR_XFER, ...)` then
    /// `goto cleanup`; log.c:606-607 sets `got_xfer_error`
    pub(crate) fn settle_set_file_attrs(
        &mut self,
        role: &str,
        result: Result<(), ::metadata::MetadataError>,
    ) -> Result<(), LocalCopyError> {
        let Err(error) = result else {
            return Ok(());
        };
        let fname = logging::full_fname(error.path());
        self.settle_set_file_attrs_named(role, Err(error), &fname)
    }

    /// [`Self::settle_set_file_attrs`] with the `full_fname()` rendering
    /// supplied by the caller, for a name the destination path cannot carry
    /// (the `.` of a transfer root).
    pub(crate) fn settle_set_file_attrs_named(
        &mut self,
        role: &str,
        result: Result<(), ::metadata::MetadataError>,
        fname: &str,
    ) -> Result<(), LocalCopyError> {
        let Err(error) = result else {
            return Ok(());
        };
        let Some(text) = error.set_file_attrs_text(fname) else {
            return Err(map_metadata_error(error));
        };
        logging::escape::eprint_terminal_fmt(format_args!("rsync: [{role}] {text}"));
        self.record_create_error();
        Ok(())
    }

    /// Records that a source file ended before the length this transfer was
    /// sized from, and suppresses deletions like any other general I/O error.
    ///
    /// Upstream reaches the same state through `map_ptr()`: a `read()` that
    /// returns 0 with the window unfilled stores `ENODATA` in `map->status`
    /// (fileio.c:525-531), `unmap_file()` hands that status back
    /// (fileio.c:551), and the sender turns it into `io_error |=
    /// IOERR_GENERAL` plus one `read errors mapping %s` line at `FERROR_XFER`
    /// before moving on to the next entry (sender.c:886-894).
    pub(super) fn record_source_read_error(&mut self) {
        self.source_read_error = true;
        self.transfer_io_error = true;
        self.source_read_events += 1;
    }

    /// Monotonic count of short-source-read reports. A transfer pass snapshots
    /// it before copying and compares after: a difference means THIS pass read
    /// a source that ended early, so its staged result is inconsistent and the
    /// pass must be discarded and redone. The sticky
    /// [`source_read_error_occurred`](Self::source_read_error_occurred) flag
    /// cannot carry that per-pass signal once any earlier file has set it.
    pub(in crate::local_copy) const fn source_read_events(&self) -> u64 {
        self.source_read_events
    }

    /// Starts a copy pass whose temp earns `promotion` once literal data
    /// lands. upstream: receiver.c:1052 clears `cleanup_got_literal` per file.
    pub(in crate::local_copy) fn arm_literal_latch(
        &mut self,
        promotion: Option<crate::local_copy::PartialPromotion>,
    ) {
        self.literal_latch.arm(promotion);
    }

    /// Records that literal data is about to reach the destination.
    /// upstream: receiver.c:602 `cleanup_got_literal = 1`.
    #[inline]
    pub(super) fn note_literal(&mut self) {
        self.literal_latch.note();
    }

    /// Ends a copy pass, returning whether it wrote literal data.
    pub(in crate::local_copy) fn take_literal_latch(&mut self) -> bool {
        self.literal_latch.take()
    }

    /// Reports whether a short source read must force `RERR_PARTIAL` (23).
    ///
    /// Deliberately not gated on `--ignore-errors`: that flag decides whether
    /// the sender *transmits* its `io_error` to the peer and whether the
    /// delete pass proceeds, not whether the process that saw the read error
    /// exits non-zero.
    pub(super) const fn source_read_error_occurred(&self) -> bool {
        self.source_read_error
    }

    /// Records that the delete emitter stepped over a genuine unlink/rmdir
    /// error during a recursive peel. The pass still deletes the rest of the
    /// tree; this flag only forces the final `RERR_PARTIAL` (exit 23) exit
    /// code.
    ///
    /// upstream: `delete.c:373-376` - `delete_item()` logs each un-removable
    /// entry via `rsyserr(FERROR_XFER, ...)`, which sets `got_xfer_error`
    /// (`log.c:606-607`); `cleanup.c:236-237` then exits `RERR_PARTIAL`.
    pub(super) fn record_delete_io_error(&mut self) {
        self.delete_io_error = true;
    }

    /// Reports whether a swallowed delete-pass error must force
    /// `RERR_PARTIAL` (exit 23). `--ignore-errors` suppresses it.
    ///
    /// Deviation from upstream: `got_xfer_error` lifts the exit to
    /// `RERR_PARTIAL` at `cleanup.c:236-237` whether or not `--ignore-errors`
    /// is set.
    pub(super) const fn io_error_requires_partial_exit(&self) -> bool {
        self.delete_io_error && !self.options.ignore_errors_enabled()
    }

    /// Reports whether a delete pass decided during the walk may proceed: no
    /// walk-time general I/O error, or `--ignore-errors`, and every filter file
    /// so far was read.
    pub(super) fn deletions_allowed(&self) -> bool {
        !self.delete_rules_unknown.get() && self.delete_pass_moves_on()
    }

    /// Reports whether the delete pass goes on from directory to directory: no
    /// walk-time general I/O error, or `--ignore-errors`. A filter file that
    /// could not be read stops the deletions but not this, so the filesystem to
    /// make room on stays the one rsync uses.
    ///
    /// upstream: generator.c `delete_in_dir()` returns on `io_error` before it
    /// moves `filesystem_dev`; `parse_filter_file()` sets no `io_error`.
    pub(super) fn delete_pass_moves_on(&self) -> bool {
        !self.walk_io_error || self.options.ignore_errors_enabled()
    }

    /// Reports whether the `--delete-after` pass may proceed: no general I/O
    /// error from either the walk or the send, or `--ignore-errors`.
    fn after_pass_deletions_allowed(&self) -> bool {
        self.deletions_allowed()
            && (!self.transfer_io_error || self.options.ignore_errors_enabled())
    }

    /// Returns `true` when the delete pass must be skipped because a general
    /// I/O error occurred and `--ignore-errors` was not given, emitting the
    /// upstream skip notice exactly once.
    ///
    /// The message is a level-0 info event, so no `--info` setting hides it
    /// and only `--quiet` does, as for upstream's bare `rprintf(FINFO, ...)`.
    /// `--ignore-errors` keeps [`Self::deletions_allowed`] true unless a filter
    /// file could not be read, so neither the warning nor the skip fires in
    /// that case - matching upstream, where the flag both suppresses the notice
    /// and lets the delete pass run.
    /// upstream: generator.c:365-372 delete_in_dir() prints "IO error
    /// encountered -- skipping file deletion" once (guarded by a static
    /// `already_warned`) and returns without deleting whenever
    /// `io_error & IOERR_GENERAL && !ignore_errors`.
    pub(super) fn delete_pass_blocked_by_io_error(&mut self) -> bool {
        let allowed = self.deletions_allowed();
        self.delete_blocked_unless(allowed)
    }

    /// The `--delete-after` counterpart of
    /// [`Self::delete_pass_blocked_by_io_error`], consulted when the after
    /// pass actually runs so it also sees every send-time error.
    ///
    /// upstream: generator.c do_delete_pass() calls delete_in_dir() only after
    /// the transfer, when io_error already holds the sender's MSG_IO_ERROR.
    pub(super) fn after_pass_blocked_by_io_error(&mut self) -> bool {
        let allowed = self.after_pass_deletions_allowed();
        self.delete_blocked_unless(allowed)
    }

    pub(super) fn delete_blocked_unless(&mut self, allowed: bool) -> bool {
        if allowed {
            return false;
        }
        if let Some(error) = self.unread_source_filter.take() {
            super::executor::report_unread_source_filter(self, &error);
        }
        if !self.io_error_delete_warning_emitted {
            self.io_error_delete_warning_emitted = true;
            info_log!(Misc, 0, "IO error encountered -- skipping file deletion");
        }
        true
    }
}

/// The directory absolute-path rules match under when a side works in `dir`.
///
/// upstream: exclude.c:1022-1027 reads `curr_dir`, which change_dir() fills
/// from getcwd() (util1.c), so the directory is resolved as the kernel sees it.
/// A destination not yet created resolves lexically.
fn current_dir_abs_root(dir: &Path) -> Option<Arc<Path>> {
    let resolved = fs::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .ok()?;
    filters::abs_rule_root(&resolved, None)
}
