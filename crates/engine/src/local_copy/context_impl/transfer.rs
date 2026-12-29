#[cfg(test)]
thread_local! {
    /// Bytes charged to the bandwidth limiter on this thread; the seam the
    /// `--bwlimit` accounting test reads.
    static LIMITER_BYTES_CHARGED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Drains the bytes charged to the bandwidth limiter on the calling thread.
#[cfg(test)]
pub(crate) fn take_limiter_bytes_charged() -> u64 {
    LIMITER_BYTES_CHARGED.with(|charged| charged.replace(0))
}

/// Words a merge file that ends the run as rsync words a filter file it cannot
/// open or read, with exit code 11. Any other error passes unchanged.
///
/// upstream: exclude.c:1729-1734 parse_filter_file().
fn name_merge_stop(error: LocalCopyError, side: LocalCopySide) -> LocalCopyError {
    let role = match side {
        LocalCopySide::Sender => "sender",
        LocalCopySide::Generator => "generator",
        LocalCopySide::Receiver => "receiver",
    };
    let line = match error.kind() {
        LocalCopyErrorKind::Io { source, .. } => {
            filters::PerDirMergeStop::of(source).map(|stop| stop.line("rsync", role))
        }
        _ => None,
    };
    line.map_or(error, |line| LocalCopyError::file_io(side, line))
}

/// What the per-directory merge files are loaded for.
#[derive(Clone, Copy, PartialEq)]
enum MergeScan {
    /// The source walk.
    Walk,
    /// A listing of the source ahead of the walk.
    Listing,
    /// The scan of a destination directory for extraneous entries.
    Deletion,
}

impl MergeScan {
    /// Whether `error` only says that `candidate` itself could not be read, and
    /// this scan goes on without it. A file that ends the run does so here too,
    /// before anything is deleted.
    ///
    /// The walk passes over a file that may not be opened and a symlink that
    /// leads to itself. It stops at any other failure, which it reports.
    fn passes_over(self, error: &LocalCopyError, candidate: &Path) -> bool {
        let LocalCopyErrorKind::Io { path, source, .. } = error.kind() else {
            return false;
        };
        path == candidate
            && filters::PerDirMergeStop::of(source).is_none()
            && match self {
                Self::Walk => {
                    source.kind() == std::io::ErrorKind::PermissionDenied
                        || fast_io::is_symlink_refusal(source)
                }
                Self::Listing => true,
                Self::Deletion => false,
            }
    }
}

impl CopyContext<'_> {
    /// Returns an interrupt-signal error once a shutdown signal has been
    /// received.
    ///
    /// Polled inside the per-chunk copy loops so a large single-file transfer
    /// stops promptly mid-file. Unwinding then runs the destination guard's
    /// finalisation (moving the temp onto its `--partial`/`--partial-dir`
    /// destination) in normal, non-signal context. upstream: receiver.c's
    /// per-block loop checks for a pending signal via `io_flush`/`check_timeout`.
    ///
    /// The abort is reported as [`LocalCopyError::interrupted`] (exit code 20,
    /// `RERR_SIGNAL`), not a per-file `RERR_PARTIAL`, so the single diagnostic
    /// matches upstream's `received SIGINT, SIGTERM, or SIGHUP (code 20)` line.
    pub(super) fn check_shutdown(&self) -> Result<(), LocalCopyError> {
        if fast_io::signal::shutdown_requested() {
            return Err(LocalCopyError::interrupted());
        }
        Ok(())
    }

    /// Charges `bytes` of the token stream to the bandwidth limiter, which
    /// pauses the copy when it is ahead of the rate.
    ///
    /// The bytes are charged in the pieces rsync writes, so no pause lasts
    /// longer than one piece, and a signal, `--stop-at` or `--timeout` is seen
    /// between two pauses. A pause is not an idle peer: it restarts the
    /// `--timeout` clock.
    ///
    /// upstream: io.c perform_io() clamps each write to `bwlimit_writemax`,
    /// calls sleep_for_bwlimit() and checks `got_kill_signal` and
    /// `stop_at_utime` once per write.
    fn register_limiter_bytes(&mut self, bytes: u64) -> Result<(), LocalCopyError> {
        let mut left = usize::try_from(bytes).unwrap_or(usize::MAX);
        while left > 0
            && let Some(limiter) = self.limiter.as_mut()
        {
            let piece = limiter.recommended_read_size(left);
            let sleep = limiter.register(piece);
            #[cfg(test)]
            LIMITER_BYTES_CHARGED.with(|charged| charged.set(charged.get() + piece as u64));
            left -= piece;
            if !sleep.is_noop() {
                self.summary.record_bandwidth_sleep(sleep.requested());
                self.register_progress();
                self.check_shutdown()?;
                self.enforce_timeout()?;
            }
        }
        Ok(())
    }

    /// Whether the filter rules name merge files to read in every directory.
    #[cfg(unix)]
    pub(super) fn reads_dir_merge_files(&self) -> bool {
        self.filter_program
            .as_ref()
            .is_some_and(|program| !program.dir_merge_rules().is_empty())
    }

    /// Loads per-dir-merge filter files for a source directory, pushing this
    /// directory's rules onto the shared source-side filter stacks. Returns a
    /// guard that pops them on drop.
    pub(super) fn enter_directory(
        &self,
        source: &Path,
        relative_dir: Option<&Path>,
    ) -> Result<DirectoryFilterGuard, LocalCopyError> {
        self.enter_directory_for_path(source, relative_dir, MergeScan::Walk, &self.dir_merge)
            .map_err(|error| name_merge_stop(error, LocalCopySide::Sender))
    }

    /// Like [`Self::enter_directory`], for a listing made ahead of the walk: a
    /// merge file that cannot be read is passed over, and the others in the
    /// directory still apply.
    ///
    /// upstream: exclude.c:1721-1739 `parse_filter_file()` returns without an
    /// error unless a rule file named it.
    pub(super) fn enter_directory_for_listing(
        &self,
        source: &Path,
        relative_dir: Option<&Path>,
    ) -> Result<DirectoryFilterGuard, LocalCopyError> {
        self.enter_directory_for_path(source, relative_dir, MergeScan::Listing, &self.dir_merge)
            .map_err(|error| name_merge_stop(error, LocalCopySide::Sender))
    }

    /// Loads per-dir-merge filter files from the destination directory before a
    /// deletion scan, pushing exactly this directory's rules onto the shared
    /// per-directory filter stacks and returning a guard that pops them (and
    /// restores any inherited entries a `clear` directive wiped) on drop.
    ///
    /// upstream: delete.c:166 - `delete_dir_contents()` calls
    /// `push_local_filters(fname, dlen)` with the destination directory so the
    /// receiver applies any `: filter` rules found in the directory being
    /// scanned for extraneous entries. The returned guard pops the loaded rules
    /// when it drops, mirroring the matching `pop_local_filters()` call on
    /// `delete.c:258`.
    ///
    /// # Incremental isolation (PEX, #333)
    ///
    /// The destination scan runs while the source-visible per-directory filter
    /// stacks are already populated to the current traversal depth. Rather than
    /// cloning the entire ancestor stack before the load and restoring it
    /// verbatim afterwards (O(depth) per visit, O(depth^2) across the walk),
    /// this pushes ONLY this directory's destination merge rules and undoes
    /// exactly that delta on drop:
    ///
    /// - the single dynamic frame, the single ephemeral frame, and every
    ///   `layers[index].push` is balanced by
    ///   [`DirectoryFilterGuard`]'s normal per-index pop (identical to the
    ///   source-side guard);
    /// - the ONLY unbalanced mutation is a `clear` directive
    ///   (`clear_inherited`) calling `layers[index].clear()`, which discards inherited entries the
    ///   per-index pop cannot restore (exclude.c:900 keeps inherited rules in
    ///   `lp->head` an arbitrary number of indices deep). Those wiped vectors
    ///   are captured before the clear and restored after the pop, so the
    ///   source-visible state is left byte-identical to before the load.
    ///
    /// This mirrors upstream's persistent `delete_filt` chain (`change_local_
    /// filter_dir` pops filters at depth > current, then pushes this dir's
    /// local filters) without ever cloning the source-side chain.
    pub(crate) fn enter_destination_for_deletion(
        &self,
        destination: &Path,
        relative_dir: Option<&Path>,
    ) -> Result<DirectoryFilterGuard, LocalCopyError> {
        self.enter_directory_for_path(
            destination,
            relative_dir,
            MergeScan::Deletion,
            &self.delete_dir_merge,
        )
        .map_err(|error| name_merge_stop(error, LocalCopySide::Generator))
    }

    /// Advances the persistent destination delete-filter chain to `destination`.
    ///
    /// Mirrors upstream `change_local_filter_dir` (exclude.c:974): drops the
    /// frames of directories that are not above `destination`, then loads this
    /// directory's per-dir merge files onto the isolated
    /// [`Self::delete_dir_merge`] chain, inheriting the rules of the frames that
    /// stay. The pushed guard is retained (not dropped at scope exit) so a
    /// parent's `.rsync-filter` rules keep protecting a subdirectory's entries
    /// from deletion. Called once per destination directory the delete pass
    /// visits.
    ///
    /// During a `--delete-during`/`--delete-before` sweep the destination merge
    /// files are not present yet, so the loaded frames are empty and the chain
    /// protects nothing - matching upstream, where the receiver has not merged
    /// the directory's rules before the during-delete pass runs.
    pub(crate) fn sync_delete_filter_chain(
        &self,
        destination: &Path,
        relative_dir: Option<&Path>,
    ) -> Result<(), LocalCopyError> {
        let name = relative_dir.unwrap_or_else(|| Path::new(""));
        while self
            .delete_filter_chain
            .borrow()
            .last()
            .is_some_and(|(held, _)| held == name || !name.starts_with(held))
        {
            // Dropping the guard pops exactly this directory's frame off the
            // isolated delete chain (deepest-first, LIFO).
            self.delete_filter_chain.borrow_mut().pop();
        }
        self.enter_delete_parents(destination, name)?;
        self.push_delete_filter_frame(destination, name)
    }

    /// Loads the frames that the chain lacks for the directories above `name`.
    ///
    /// The walk visits such a directory itself, except under `--relative`: there
    /// the directories above an operand are listed without their contents. The
    /// delete pass reads their rules and deletes nothing in them.
    ///
    /// upstream: generator.c:443-446 `do_delete_pass()`, generator.c:2366-2367
    /// `recv_generator()` and generator.c:3336-3337 `generate_files()` call
    /// `change_local_filter_dir()` for a directory without `FLAG_CONTENT_DIR`.
    fn enter_delete_parents(&self, destination: &Path, name: &Path) -> Result<(), LocalCopyError> {
        let reads_rule_files = self
            .receiver_filter_program
            .as_ref()
            .is_some_and(|program| !program.dir_merge_rules().is_empty());
        if !reads_rule_files {
            return Ok(());
        }
        let held = self
            .delete_filter_chain
            .borrow()
            .last()
            .map(|(held, _)| held.clone());
        let mut parents: Vec<(&Path, &Path)> = destination
            .ancestors()
            .zip(name.ancestors())
            .skip(1)
            .take_while(|(_, parent)| held.as_deref() != Some(*parent))
            .filter(|(_, parent)| self.root_listed || !parent.as_os_str().is_empty())
            .collect();
        while let Some((directory, parent)) = parents.pop() {
            // The copy puts a directory in the place of a symlink that it does
            // not follow, so the rules behind one are not the destination's.
            let is_usable = fast_io::destination_at::symlink_metadata_secure(directory)
                .is_ok_and(|existing| self.is_usable_parent(directory, &existing));
            if !is_usable {
                break;
            }
            self.push_delete_filter_frame(directory, parent)?;
        }
        Ok(())
    }

    /// Loads the merge files of `directory`, listed as `name`, onto the chain.
    fn push_delete_filter_frame(
        &self,
        directory: &Path,
        name: &Path,
    ) -> Result<(), LocalCopyError> {
        let guard = self.enter_destination_for_deletion(directory, non_empty_path(name))?;
        self.delete_filter_chain
            .borrow_mut()
            .push((name.to_path_buf(), guard));
        Ok(())
    }

    fn enter_directory_for_path(
        &self,
        directory: &Path,
        relative_dir: Option<&Path>,
        scan: MergeScan,
        stacks: &DirectoryFilterHandles,
    ) -> Result<DirectoryFilterGuard, LocalCopyError> {
        let source = directory;
        // The destination scan loads the receiver's merge rules, the source
        // walk the sender's.
        let program = if scan == MergeScan::Deletion {
            &self.receiver_filter_program
        } else {
            &self.filter_program
        };
        let Some(program) = program else {
            return Ok(DirectoryFilterGuard::new(
                stacks.clone(),
                Vec::new(),
                false,
                false,
            ));
        };

        // Made before the stacks are borrowed, so an early return releases the
        // borrows first and then takes back what was loaded up to there.
        // Its `cleared_restores` hold what a `clear` directive wipes during a
        // destination-deletion scan, which the per-index pop cannot rebuild
        // (PEX, #333). They stay empty on the source-side path.
        let mut guard = DirectoryFilterGuard::new(stacks.clone(), Vec::new(), true, false);
        let mut layers = stacks.layers.borrow_mut();
        let mut ephemeral_stack = stacks.ephemeral.borrow_mut();
        ephemeral_stack.push(Vec::new());

        // upstream: exclude.c:900 `push_local_filters` sets `lp->tail = NULL`,
        // keeping `lp->head` so rules loaded at an ancestor depth keep matching
        // descendants. Seed the new frame's active rules AND inheritable loaded
        // segments from the parent frame, then look each active rule up in this
        // directory. Non-inheritable (`n`-modifier) segments are dropped.
        let (inherited_active, inherited_segments): (
            Vec<NestedDirMerge>,
            Vec<LoadedDynamicSegment>,
        ) = stacks.dynamic.borrow().last().map_or_default(|frame| {
            let segments = frame
                .loaded_segments
                .iter()
                .filter(|loaded| loaded.inherit)
                .cloned()
                .collect();
            (frame.active_rules.clone(), segments)
        });
        let mut new_frame = DynamicDirMergeFrame {
            active_rules: inherited_active,
            loaded_segments: inherited_segments,
        };

        // upstream: exclude.c:359-375 add_rule - a merge file that is already
        // registered is not registered again. Seed the registry with the same
        // set upstream's `mergelist_parents` holds on entry: the program's own
        // dir-merge rules (loaded per directory by the loop below) plus the
        // rules inherited from the parent frame. Without this, a `.rsync-filter`
        // whose own body names `.rsync-filter` re-registers itself on every
        // pass and the growing loop below never terminates.
        let mut registry = MergeFileRegistry::default();
        for rule in program.dir_merge_rules() {
            registry.register(rule.pattern());
        }
        for rule in &new_frame.active_rules {
            registry.register(&rule.pattern);
        }

        for (index, rule) in program.dir_merge_rules().iter().enumerate() {
            let candidate = resolve_dir_merge_path(source, rule.pattern());

            // A program-level dir-merge directive is the operator's own: it is
            // built from a `FilterRuleSpec`, which carries no provenance and so
            // renders as `RuleSource::Argument` everywhere else on this path.
            // (A `:` rule that reached the program out of a `--filter '. file'`
            // merge would want redacting, but `FilterRuleSpec` cannot say so
            // yet; the rules this scan discovers *inside* merge files take the
            // file-sourced arm below.)
            let present = match dir_merge_file_present(
                &candidate,
                rule.pattern(),
                filters::RuleSource::Argument,
            ) {
                Err(error) if scan.passes_over(&error, &candidate) => {
                    self.note_unread_source_filter(error);
                    continue;
                }
                present => present?,
            };
            if !present {
                continue;
            }

            record_filter_file_load();
            let mut visited = Vec::new();
            let mut entries = match load_dir_merge_rules_recursive(
                candidate.as_path(),
                rule.options(),
                self.options.delete_excluded_enabled(),
                &mut visited,
                MergeFileOrigin::Argument,
                self.options.cvs_session(),
            ) {
                Err(error) if scan.passes_over(&error, &candidate) => {
                    self.note_unread_source_filter(error);
                    continue;
                }
                entries => entries?,
            };

            let mut segment = FilterSegment::default();
            for compiled in entries.rules.drain(..) {
                // upstream: exclude.c:297-304 add_rule - an anchored pattern in a
                // per-dir merge file is rooted at the merge file's directory, not
                // the transfer root: `pre_len = dirbuf_len - module_dirlen - 1`
                // prepends the dir prefix. Mirror that so `- /file1` in `foo/.filt`
                // matches `foo/file1`, not a top-level `file1`.
                // upstream: exclude.c:1013 - `if (!(name_flags & NAME_IS_XATTR)
                // ^ !(ex->rflags & FILTRULE_XATTR)) return 0;`. An `x` rule
                // matches xattr names and NOTHING else, so it must never join
                // the path chain. Measured against rsync 3.5.0: with
                // `-x user.foo` in a `.rsync-filter`, upstream transfers a FILE
                // named `user.foo` while oc silently dropped it.
                //
                // oc has no per-directory xattr chain yet, so such a rule is
                // inert here rather than applied to xattr names - strictly
                // closer to upstream than deleting the wrong file. The residual
                // is named in the PR body, not hidden.
                if compiled.is_xattr_only() {
                    continue;
                }
                let compiled = anchor_dir_merge_rule(compiled, relative_dir);
                if let Err(error) = segment.push_rule(compiled) {
                    return Err(filter_program_local_error(&candidate, &error));
                }
            }

            // The `:e` self-exclude is NOT synthesised here. upstream builds it
            // at REGISTRATION into the enclosing list (exclude.c:1558-1571), so
            // it exists whether or not this directory holds a file by that
            // name; oc mirrors that at the two registration seams
            // (core `client/run/filters.rs` for a `--filter=:e`, and
            // `dir_merge::load` for a `:e` nested in a merge file). Adding it
            // again on this load path would exclude the name twice.

            let has_segment = !segment.is_empty();
            let clear_inherited = entries.clear_inherited;

            // upstream: exclude.c:886-888 - dir-merge directives found in a
            // top-level merge file register per-directory rules that the growing
            // push loop then loads against this same directory (and descendants).
            // Append them to the dynamic frame's active set; the growing while
            // loop below picks them up so `dir-merge .filt2` in `bar/.filt` loads
            // `bar/.filt2` here as well as in descendants.
            registry
                .retain_unregistered(&mut new_frame.active_rules, &mut entries.nested_dir_merges);

            // If the filter file had a clear directive, we should clear inherited rules
            // from parent directories before adding any new rules from this directory.
            if clear_inherited && rule.options().inherit_rules() {
                // PEX (#333): capture the inherited entries this clear discards
                // BEFORE wiping them, but only once per index and only for the
                // destination-deletion scan. The captured vectors are restored
                // after the guard's per-index pop so source-visible state is
                // left byte-identical (the per-index pop alone cannot rebuild
                // cleared inherited entries - exclude.c:900).
                if scan == MergeScan::Deletion
                    && !guard
                        .cleared_restores
                        .iter()
                        .any(|restore| restore.index == index)
                {
                    guard.cleared_restores.push(ClearedLayerRestore {
                        index,
                        layer: layers[index].clone(),
                    });
                }
                layers[index].clear();
                // Remove any indices we may have added for parent directories
                // in this same traversal (shouldn't happen normally, but be safe)
                guard.indices.retain(|&i| i != index);
            }

            if !has_segment {
                continue;
            }

            if rule.options().inherit_rules() {
                layers[index].push(segment);
                guard.indices.push(index);
            } else if let Some(current) = ephemeral_stack.last_mut() {
                current.push((index, segment));
            }
        }

        drop(layers);

        // upstream: exclude.c:886-888 - walk the GROWING active-rule list so a
        // dir-merge directive registered while loading an inherited file (or a
        // top-level merge file above) is itself loaded against THIS directory.
        // Loading a rule may append further nested rules; the re-read bound then
        // picks them up. This makes `:C` load `.cvsignore` for the current dir
        // and a same-directory nested `dir-merge` apply to the current dir.
        let mut next_index = 0usize;
        while next_index < new_frame.active_rules.len() {
            let rule = new_frame.active_rules[next_index].clone();
            next_index += 1;
            let loaded = match self.load_nested_dir_merge(source, relative_dir, &rule) {
                Err(error)
                    if scan.passes_over(&error, &resolve_dir_merge_path(source, &rule.pattern)) =>
                {
                    self.note_unread_source_filter(error);
                    continue;
                }
                loaded => loaded?,
            };
            let Some(mut loaded) = loaded else { continue };
            if let Some(segment) = loaded.segment.take() {
                new_frame.loaded_segments.push(LoadedDynamicSegment {
                    segment,
                    inherit: rule.options.inherit_rules(),
                });
            }
            // Registration is what bounds this loop: a merge file already
            // active is dropped here, mirroring upstream's `free_filter(rule);
            // return;` (exclude.c:373-374), so a self-referential or mutually
            // recursive dir-merge terminates instead of growing the list.
            registry.retain_unregistered(&mut new_frame.active_rules, &mut loaded.nested);
        }

        drop(ephemeral_stack);

        stacks.dynamic.borrow_mut().push(new_frame);

        guard.dynamic_active = true;
        Ok(guard)
    }

    /// Resolves a single nested `dir-merge` rule against `source` and loads its
    /// filter file (if present), returning the compiled segment and any further
    /// nested dir-merge rules the file registered.
    ///
    /// Anchored patterns are rewritten relative to `relative_dir` to mirror
    /// upstream `exclude.c:297-304 add_rule`.
    fn load_nested_dir_merge(
        &self,
        source: &Path,
        relative_dir: Option<&Path>,
        rule: &NestedDirMerge,
    ) -> Result<Option<LoadedNestedDirMerge>, LocalCopyError> {
        let candidate = resolve_dir_merge_path(source, &rule.pattern);
        // Every `NestedDirMerge` came out of a merge file's *contents* - the
        // only producer is `DirMergeEntries::nested_dir_merges` - so upstream
        // describes it as `a file read earlier` (exclude.c:78) and its text
        // must not reach a diagnostic.
        if !dir_merge_file_present(
            &candidate,
            &rule.pattern,
            filters::RuleSource::FileReadEarlier,
        )? {
            return Ok(None);
        }

        record_filter_file_load();
        let mut visited = Vec::new();
        let mut entries = load_dir_merge_rules_recursive(
            candidate.as_path(),
            &rule.options,
            self.options.delete_excluded_enabled(),
            &mut visited,
            MergeFileOrigin::NamedByFile,
            self.options.cvs_session(),
        )?;

        let mut segment = FilterSegment::default();
        for compiled in entries.rules.drain(..) {
            let compiled = anchor_dir_merge_rule(compiled, relative_dir);
            segment
                .push_rule(compiled)
                .map_err(|error| filter_program_local_error(&candidate, &error))?;
        }

        // No self-exclude here either - see the note on the sibling load site
        // above. This function is reached only after the named file is found,
        // which is exactly the condition upstream does NOT place the rule
        // behind.

        Ok(Some(LoadedNestedDirMerge {
            segment: (!segment.is_empty()).then_some(segment),
            nested: entries.nested_dir_merges,
        }))
    }

    /// Returns a mutable reference to the running transfer summary.
    pub(super) const fn summary_mut(&mut self) -> &mut LocalCopySummary {
        &mut self.summary
    }

    /// Returns a reference to the running transfer summary.
    pub(super) const fn summary(&self) -> &LocalCopySummary {
        &self.summary
    }

    /// Records a completed copy action: updates the `--stats` created-entry
    /// counters, forwards the record to the observer, and appends it to the
    /// event log when event collection is enabled.
    pub(super) fn record(&mut self, mut record: LocalCopyRecord) {
        // Fix the record's place in the output stream here, before either
        // consumer sees it, so the observer's copy and the logged copy carry
        // the same key. This is the moment the action becomes observable, and
        // it is the only ordering the renderer can reconstruct once the two
        // output channels are drained at different times.
        record.stamp();

        // upstream: flist.c:3162 - the sender never strips the leading slash
        // of an absolute `--relative` name, so every row it logs carries it.
        // A deletion is logged by the generator (log.c:1172 log_delete()),
        // whose list had the slash stripped (flist.c:3408-3411).
        if self.sender_names_rooted && !matches!(record.action(), LocalCopyAction::EntryDeleted) {
            record.mark_sender_name_rooted();
        }

        // upstream: receiver.c:998-1012 / sender.c:646-659 - every ITEM_IS_NEW
        // entry bumps `stats.created_*` for its type, whether or not file data
        // moved. `was_created()` is the ITEM_IS_NEW mirror; classify by action
        // to hit the right per-type counter. Directories are counted separately
        // via `record_directory`/`mark_destination_root_created` (which also
        // covers the synthesized root that has no record here), so they are
        // skipped. Runs for both real and dry-run records, matching upstream's
        // dry-run `--stats` accounting.
        if record.was_created() {
            match record.action() {
                LocalCopyAction::DataCopied | LocalCopyAction::HardLink => {
                    self.summary.record_created_regular_file();
                }
                LocalCopyAction::SymlinkCopied => self.summary.record_created_symlink(),
                LocalCopyAction::DeviceCopied => self.summary.record_created_device(),
                LocalCopyAction::FifoCopied => self.summary.record_created_special(),
                _ => {}
            }
        }
        // upstream: generator.c itemize() writes an `NDX` + iflags word into
        // the batch stream for every created directory, symlink, and special
        // (no `ITEM_TRANSFER`, so no sum_head follows). A regular file carries
        // its word in the delta entry reserved by `begin_batch_file_delta()`,
        // so record only the created non-regular ones here. The transfer root
        // (".") counts too: 3.5.1 batches carry `cd+++++++++ ./` for a root the
        // copy created. Without this an upstream `--read-batch` peer
        // under-counts created dirs/symlinks and, for a special, aborts with
        // exit 23 (receiver.c:785 no_batched_update).
        if record.was_created() {
            const ITEM_REPORT_CHANGE: u16 = 1 << 1;
            const ITEM_IS_NEW: u16 = 1 << 13;
            const ITEM_LOCAL_CHANGE: u16 = 1 << 14;
            let iflags = match record.action() {
                // upstream: generator.c:2305-2307 - a created directory is
                // itemized ITEM_LOCAL_CHANGE, and itemize() ORs in ITEM_IS_NEW.
                LocalCopyAction::DirectoryCreated => Some(ITEM_LOCAL_CHANGE | ITEM_IS_NEW),
                // upstream: generator.c:2448-2453 / :2537-2540 - a created
                // symlink or special is itemized
                // ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE + ITEM_IS_NEW.
                LocalCopyAction::SymlinkCopied
                | LocalCopyAction::DeviceCopied
                | LocalCopyAction::FifoCopied => {
                    Some(ITEM_LOCAL_CHANGE | ITEM_REPORT_CHANGE | ITEM_IS_NEW)
                }
                _ => None,
            };
            if let Some(iflags) = iflags {
                self.record_batch_metadata_item(iflags);
            }
        }
        // upstream: generator.c:595-669 itemize() ALSO writes an NDX + iflags
        // word for a metadata-only change to an EXISTING non-regular entry (a
        // dir, symlink, or special the quick-check kept but whose attributes
        // changed), the transfer root (".") included, carrying only the
        // ITEM_REPORT_* bits - no ITEM_IS_NEW / ITEM_LOCAL_CHANGE /
        // ITEM_TRANSFER, so no sum_head follows. Without it an upstream
        // `--read-batch -i` of an oc batch shows no `.d`/`.L`/`.S` row for such
        // an entry; the metadata still applies from the flist, so this is `-i`
        // fidelity only, not a data/exit/count change. A regular file's
        // metadata-only change carries its word in the delta entry and is a
        // separate, broader gap that stays out of scope here.
        if !record.was_created() && matches!(record.action(), LocalCopyAction::MetadataReused) {
            // Non-regular = a directory (via the record flag, which is set even
            // when no metadata snapshot is attached) or any snapshot whose kind
            // is not a plain file (symlink / fifo / device / socket).
            let is_non_regular = record.is_directory()
                || record
                    .metadata()
                    .is_some_and(|meta| meta.kind() != LocalCopyFileKind::File);
            if is_non_regular {
                // record_batch_metadata_item drops iflags == 0 (the
                // SIGNIFICANT_ITEM_FLAGS gate), so a truly no-op MetadataReused
                // adds nothing to the batch.
                self.record_batch_metadata_item(batch_report_iflags(&record.change_set(), false));
            }
        }
        // upstream: generator.c:595-631 itemize() - a regular file sent over an
        // existing destination carries the same report bits in the iflags word
        // ahead of its data (sender.c:483 write_ndx_and_attrs()), so an upstream
        // `--read-batch -i` prints `>f.st......` for it, not `>f.........`.
        if self.batch_report_slot.is_some()
            && !record.was_created()
            && matches!(record.action(), LocalCopyAction::DataCopied)
        {
            self.record_batch_transfer_report(batch_report_iflags(&record.change_set(), true));
        }
        self.tally_item(&record);
        if let Some(observer) = &mut self.observer {
            observer.handle(record.clone());
        }
        if let Some(events) = &mut self.events {
            events.push(record);
        }
    }

    /// Records progress and, if an observer is registered, reports the
    /// current transfer position for `relative`.
    pub(super) fn notify_progress(
        &mut self,
        relative: &Path,
        total_bytes: Option<u64>,
        transferred: u64,
        elapsed: Duration,
    ) {
        self.register_progress();
        if self.observer.is_none() {
            return;
        }

        if let Some(observer) = &mut self.observer {
            observer.handle_progress(LocalCopyProgress::new(
                relative,
                transferred,
                total_bytes,
                elapsed,
            ));
        }
    }

    /// The error upstream reports for a premature EOF while mapping a source.
    ///
    /// # Upstream Reference
    ///
    /// - `fileio.c:528`: `map->status = nread ? errno : ENODATA` - a `read()`
    ///   that returns 0 with the window unfilled is reported as `ENODATA`,
    ///   which `strerror` renders as "No data available".
    /// - `fileio.c:28-29`: `#ifndef ENODATA / #define ENODATA EAGAIN` - the
    ///   same fallback shape for platforms that lack the code.
    #[cfg(unix)]
    fn premature_eof_error() -> io::Error {
        io::Error::from_raw_os_error(fast_io::errno::ENODATA)
    }

    /// Non-Unix counterpart of [`Self::premature_eof_error`]. `ENODATA` has no
    /// portable numeric value here, so the text is carried directly;
    /// `upstream_io_error` passes a non-OS message through verbatim.
    #[cfg(not(unix))]
    fn premature_eof_error() -> io::Error {
        io::Error::other("No data available")
    }

    /// Diagnoses a source that ended before the length this transfer was sized
    /// from - it shrank after the file list recorded it - and lets the run
    /// continue with the remaining entries.
    ///
    /// Every content path funnels its byte count through here so the five of
    /// them cannot drift: a `copy_file_range` that returns short, a dense read
    /// loop that hits EOF early, the sparse loop, the opt-in io_uring
    /// data-write mover whose `read_to_end` came up short, and the delta loop
    /// that runs whenever `--no-whole-file` finds a basis to match against all
    /// describe the same upstream condition. Upstream has one mover, `map_ptr()`, so a
    /// path that skips this call reports data loss as success on exactly the
    /// inputs that reach it - for the delta loop, a destination that already
    /// exists.
    ///
    /// # Upstream Reference
    ///
    /// - `fileio.c:525-531`: `map_ptr()` records `ENODATA` when a `read()`
    ///   returns 0 with the window unfilled ("the file has changed mid
    ///   transfer"), or `errno` when the read fails outright; the first status
    ///   wins.
    /// - `sender.c:886-894`: `j = unmap_file(mbuf); if (j) { io_error |=
    ///   IOERR_GENERAL; rsyserr(FERROR_XFER, j, "read errors mapping %s",
    ///   full_fname(fname)); }` - one line, then the loop moves to the next
    ///   file-list entry, and the run finishes `RERR_PARTIAL` (23).
    pub(super) fn note_short_source_read(&mut self, source: &Path, copied: u64, expected: u64) {
        if copied >= expected {
            return;
        }
        self.record_source_read_error();
        logging::escape::eprint_terminal_fmt(format_args!(
            "rsync: [sender] read errors mapping \"{}\": {}",
            source.display(),
            crate::local_copy::upstream_io_error(&Self::premature_eof_error()),
        ));
    }

    /// Copies file contents from `reader` to `writer`, dispatching to a delta,
    /// sparse, or plain streaming path depending on the arguments. Reports
    /// progress to the observer and enforces the bandwidth limiter and
    /// inactivity timeout along the way.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn copy_file_contents(
        &mut self,
        reader: &mut fs::File,
        writer: &mut fs::File,
        buffer: &mut [u8],
        sparse: bool,
        compress: bool,
        whole_file_enabled: bool,
        source: &Path,
        destination: &Path,
        relative: &Path,
        delta: Option<&DeltaSignatureIndex>,
        total_size: u64,
        initial_bytes: u64,
        preallocated_len: u64,
        start: Instant,
        basis: DeltaBasis,
    ) -> Result<FileCopyOutcome, LocalCopyError> {
        if let Some(index) = delta {
            return self.copy_file_contents_with_delta(
                reader,
                writer,
                buffer,
                sparse,
                source,
                destination,
                relative,
                index,
                total_size,
                initial_bytes,
                preallocated_len,
                start,
                basis,
            );
        }

        let expected_remaining = total_size.saturating_sub(initial_bytes);

        // Fast path: hand the whole file to the kernel. `fast_io` tries
        // io_uring first and falls back to copy_file_range; neither performs a
        // userspace read, so both are gated together by the one policy the
        // operator sets with `--no-zero-copy`. Without that conjunct the flag
        // is inert here: `apply_zero_copy_policy` only swaps the
        // clone/reflink tier, which never reaches these movers.
        //
        // Requires no sparse detection, no compression, no bandwidth limiter.
        // Disabled for append mode (initial_bytes > 0) because copy_file_range
        // and io_uring on Linux do not reliably respect the seeked file position
        // when both source and destination have been seeked to non-zero offsets.
        // upstream: receiver.c - append path uses standard read/write loop.
        //
        // `--no-whole-file` disqualifies it as well. This is the fourth mover
        // that hands a whole file to the kernel unread, and the other three
        // already refuse on that flag - `clonefile::eligible`,
        // `ficlone::eligible` and `wincopy::eligible` each carry
        // `whole_file_enabled`. Leaving it off here made the executor decline a
        // reflink of a file while still handing the identical file to io_uring
        // or copy_file_range, so the operator's request was honoured by three
        // tiers and ignored by the fourth. It also hid the source read from
        // everything that observes one, which is how upstream's
        // `source-change-size-continues` cell sees a changing source at all.
        //
        // The default local copy keeps the fast path: upstream forces
        // `whole_file = 1` for a local transfer that did not ask otherwise
        // (main.c:688-691, `if (whole_file < 0 && !write_batch) whole_file = 1;`),
        // so only an explicit --no-whole-file, --append or --write-batch lands
        // in the read loop below.
        if whole_file_enabled
            && self.options.kernel_content_copy_allowed()
            && self.mover_allowed(DataMover::Kernel)
            && !sparse
            && !compress
            && self.limiter.is_none()
            && initial_bytes == 0
            && !self.inplace_enabled()
        {
            // The kernel mover writes as it reads, so the data counts as
            // literal before the call. upstream: receiver.c:602.
            if expected_remaining > 0 {
                self.note_literal();
            }
            let copied = fast_io::copy_file_range::copy_file_contents_buffered(
                reader,
                writer,
                expected_remaining,
                buffer,
            )
            .map_err(|failure| match failure {
                fast_io::copy_file_range::CopyFailure::Read(error) => {
                    LocalCopyError::io("copy file", source, error)
                }
                fast_io::copy_file_range::CopyFailure::Write(error) => {
                    LocalCopyError::destination_write("copy file", destination, error)
                }
            })?;
            // A short return here is the kernel telling us the source ran out
            // early - the same condition upstream's read loop reports.
            self.note_short_source_read(source, copied, expected_remaining);
            if self.observer.is_some() {
                let progressed = initial_bytes.saturating_add(copied);
                self.notify_progress(relative, Some(total_size), progressed, start.elapsed());
            }
            // upstream writes these bytes through write_file(), which credits
            // every block they span (fileio.c:269-270).
            return Ok(FileCopyOutcome::new(copied, MATCHED_NONE, None)
                .with_touched_blocks(BlockTouchTracker::blocks_spanned(initial_bytes, copied)));
        }

        if sparse {
            return self.copy_file_contents_sparse(
                reader,
                writer,
                buffer,
                source,
                destination,
                relative,
                total_size,
                initial_bytes,
                expected_remaining,
                preallocated_len,
                start,
            );
        }

        let mut total_bytes: u64 = 0;
        let mut literal_bytes: u64 = 0;
        let mut batch_run = Vec::new();
        // 1MB interval amortizes clock_gettime syscalls across the copy loop.
        const TIMEOUT_CHECK_INTERVAL: u64 = 1024 * 1024;
        let mut bytes_since_timeout_check: u64 = 0;

        loop {
            if total_bytes >= expected_remaining {
                break;
            }
            self.check_shutdown()?;
            if bytes_since_timeout_check >= TIMEOUT_CHECK_INTERVAL {
                self.enforce_timeout()?;
                bytes_since_timeout_check = 0;
            }
            let chunk_len = if let Some(limiter) = self.limiter.as_ref() {
                limiter.recommended_read_size(buffer.len())
            } else {
                buffer.len()
            };

            // Never read past the length this transfer was sized from. The
            // loop guard above only stops us *between* chunks, so without this
            // a final full-buffer read moves up to a whole chunk beyond the
            // bound whenever the source has grown since it was sized.
            //
            // upstream: sender.c sizes `map_file`/`match_sums` from the
            // `do_fstat` length and walks exactly that many bytes, so bytes
            // appended after the stat are never sent. Mirror that here rather
            // than letting the destination outrun what the transfer accounted.
            let chunk_len = chunk_len.min(
                usize::try_from(expected_remaining.saturating_sub(total_bytes))
                    .unwrap_or(usize::MAX),
            );

            let read = reader
                .read(&mut buffer[..chunk_len])
                .map_err(|error| LocalCopyError::io("copy file", source, error))?;
            if read == 0 {
                break;
            }
            self.note_literal();

            writer.write_all(&buffer[..read]).map_err(|error| {
                LocalCopyError::destination_write("copy file", destination, error)
            })?;

            self.register_progress();
            let wire_bytes =
                self.record_whole_file_chunk(&mut batch_run, &buffer[..read], source)?;
            self.register_limiter_bytes(wire_bytes)?;

            total_bytes = total_bytes.saturating_add(read as u64);
            bytes_since_timeout_check = bytes_since_timeout_check.saturating_add(read as u64);
            literal_bytes = literal_bytes.saturating_add(read as u64);
            // Only compute elapsed time if we have an observer to report to
            if self.observer.is_some() {
                let progressed = initial_bytes.saturating_add(total_bytes);
                self.notify_progress(relative, Some(total_size), progressed, start.elapsed());
            }
        }

        // `read == 0` breaks out of the loop above; arriving here with fewer
        // bytes than the transfer was sized for means the source shrank.
        let tail = self.flush_whole_file_run(&mut batch_run, source)?;
        self.register_limiter_bytes(tail)?;
        self.note_short_source_read(source, total_bytes, expected_remaining);

        let outcome = FileCopyOutcome::new(literal_bytes, MATCHED_NONE, None);

        // The dense loop writes one contiguous run starting at the append
        // offset. upstream: fileio.c:269-270 credits each write_file() call.
        Ok(
            outcome.with_touched_blocks(BlockTouchTracker::blocks_spanned(
                initial_bytes,
                total_bytes,
            )),
        )
    }

    /// Sparse variant of `copy_file_contents`.
    ///
    /// Streams the source through the preallocation-aware [`SparseWriteState`]:
    /// zero runs beyond any preallocated extent become seeks (natural holes),
    /// while zero runs inside a preallocated extent are punched out so the
    /// reserved blocks are actually deallocated.
    /// upstream: fileio.c:write_sparse()
    #[allow(clippy::too_many_arguments)]
    fn copy_file_contents_sparse(
        &mut self,
        reader: &mut fs::File,
        writer: &mut fs::File,
        buffer: &mut [u8],
        source: &Path,
        destination: &Path,
        relative: &Path,
        total_size: u64,
        initial_bytes: u64,
        expected_remaining: u64,
        preallocated_len: u64,
        start: Instant,
    ) -> Result<FileCopyOutcome, LocalCopyError> {
        let mut total_bytes: u64 = 0;
        let mut literal_bytes: u64 = 0;
        let mut batch_run = Vec::new();
        // On NTFS, seek-past-zero + set_len only yields a sparse file when the
        // handle is first flagged sparse via FSCTL_SET_SPARSE. Elsewhere this
        // is a no-op (holes are implicit). Best-effort: a non-NTFS volume or a
        // refused control code falls back to a dense write, never an error.
        let _ = fast_io::mark_file_sparse(writer);
        let mut sparse_state = SparseWriteState::default();
        sparse_state.set_preallocated_len(preallocated_len);
        sparse_state.set_start_offset(initial_bytes);
        const TIMEOUT_CHECK_INTERVAL: u64 = 1024 * 1024;
        let mut bytes_since_timeout_check: u64 = 0;

        loop {
            if total_bytes >= expected_remaining {
                break;
            }
            self.check_shutdown()?;
            if bytes_since_timeout_check >= TIMEOUT_CHECK_INTERVAL {
                self.enforce_timeout()?;
                bytes_since_timeout_check = 0;
            }
            let chunk_len = if let Some(limiter) = self.limiter.as_ref() {
                limiter.recommended_read_size(buffer.len())
            } else {
                buffer.len()
            };

            // Same bound as the dense loop above: the per-iteration guard
            // cannot stop a full-buffer read from overshooting the length this
            // transfer was sized from. upstream: sender.c walks exactly the
            // `do_fstat` length.
            let chunk_len = chunk_len.min(
                usize::try_from(expected_remaining.saturating_sub(total_bytes))
                    .unwrap_or(usize::MAX),
            );

            let read = reader
                .read(&mut buffer[..chunk_len])
                .map_err(|error| LocalCopyError::io("copy file", source, error))?;
            if read == 0 {
                break;
            }
            self.note_literal();

            write_sparse_chunk(writer, &mut sparse_state, &buffer[..read], destination)?;

            self.register_progress();
            let wire_bytes =
                self.record_whole_file_chunk(&mut batch_run, &buffer[..read], source)?;
            self.register_limiter_bytes(wire_bytes)?;

            total_bytes = total_bytes.saturating_add(read as u64);
            bytes_since_timeout_check = bytes_since_timeout_check.saturating_add(read as u64);
            literal_bytes = literal_bytes.saturating_add(read as u64);
            if self.observer.is_some() {
                let progressed = initial_bytes.saturating_add(total_bytes);
                self.notify_progress(relative, Some(total_size), progressed, start.elapsed());
            }
        }

        let final_position = sparse_state.finish(writer, destination)?;
        set_output_length(writer, final_position).map_err(|error| {
            LocalCopyError::io(
                "truncate destination file",
                destination.to_path_buf(),
                error,
            )
        })?;
        self.register_progress();

        // `read == 0` breaks out of the loop above; arriving here with fewer
        // bytes than the transfer was sized for means the source shrank.
        let tail = self.flush_whole_file_run(&mut batch_run, source)?;
        self.register_limiter_bytes(tail)?;
        self.note_short_source_read(source, total_bytes, expected_remaining);

        let outcome = FileCopyOutcome::new(literal_bytes, MATCHED_NONE, None);

        Ok(outcome.with_touched_blocks(sparse_state.touched_blocks()))
    }
}

/// Maps an itemized change set onto upstream's `ITEM_REPORT_*` iflags bits.
///
/// upstream: generator.c:595-631 itemize(), rsync.h:249-259. `ITEM_REPORT_SIZE`
/// is set only for a regular file (generator.c:605 `S_ISREG`); the same bit is
/// `ITEM_REPORT_TIMEFAIL` for a symlink, so it must not reach other kinds.
fn batch_report_iflags(cs: &crate::local_copy::LocalCopyChangeSet, regular_file: bool) -> u16 {
    [
        (cs.access_time_changed(), 1 << 0),
        (cs.checksum_changed(), 1 << 1),
        (regular_file && cs.size_changed(), 1 << 2),
        (cs.time_change().is_some(), 1 << 3),
        (cs.permissions_changed(), 1 << 4),
        (cs.owner_changed(), 1 << 5),
        (cs.group_changed(), 1 << 6),
        (cs.acl_changed(), 1 << 7),
        (cs.xattr_changed(), 1 << 8),
        (cs.create_time_changed(), 1 << 10),
    ]
    .into_iter()
    .filter(|&(set, _)| set)
    .fold(0, |iflags, (_, bit)| iflags | bit)
}
