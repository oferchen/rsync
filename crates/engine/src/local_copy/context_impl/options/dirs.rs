#[cfg(all(test, unix))]
thread_local! {
    static AFTER_REFUSED_PARENT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `action` once on this thread, after the next lookup below an unusable
/// parent directory and before the copy acts on its result.
#[cfg(all(test, unix))]
pub(crate) fn set_after_refused_parent(action: impl FnOnce() + 'static) {
    AFTER_REFUSED_PARENT.set(Some(Box::new(action)));
}

#[cfg(all(test, unix))]
fn run_after_refused_parent() {
    if let Some(action) = AFTER_REFUSED_PARENT.take() {
        action();
    }
}

/// What [`CopyContext::prepare_entry_parent`] made of the directory an entry
/// is to be created in.
pub(crate) enum EntryParent {
    /// The directory exists or was created.
    Ready,
    /// The directory could not be created. That was reported, and the entry is
    /// skipped without a line of its own.
    Reported,
    /// The directory cannot be entered. The caller reports the entry itself
    /// with this error and skips it.
    Refused(io::Error),
}

impl CopyContext<'_> {
    /// Sets the safety depth offset.  Call with `1` before entering a
    /// whole-directory copy (no trailing slash), `0` for a contents copy.
    pub(super) fn set_safety_depth_offset(&mut self, offset: usize) {
        self.safety_depth_offset = offset;
    }

    /// Strips the transfer-root prefix from a relative path, producing a
    /// path suitable for `symlink_target_is_safe`.
    pub(super) fn strip_safety_prefix<'p>(&self, relative: &'p Path) -> &'p Path {
        if self.safety_depth_offset == 0 {
            return relative;
        }
        let mut components = relative.components();
        for _ in 0..self.safety_depth_offset {
            components.next();
        }
        components.as_path()
    }

    pub(super) const fn relative_paths_enabled(&self) -> bool {
        self.options.relative_paths_enabled()
    }

    pub(super) fn recursive_enabled(&self) -> bool {
        self.options.sender_half().recursive_enabled()
    }
    pub(super) const fn inc_recurse_enabled(&self) -> bool {
        self.options.inc_recurse_enabled()
    }

    pub(super) fn dirs_enabled(&self) -> bool {
        self.options.sender_half().dirs_enabled()
    }

    /// Mirrors upstream `xfer_dirs`: `recurse || -d || (list_only when
    /// neither was given)` (options.c:2775-2780).
    pub(super) fn xfer_dirs_enabled(&self) -> bool {
        self.recursive_enabled() || self.dirs_enabled() || self.list_only_enabled()
    }

    pub(super) const fn implied_dirs_enabled(&self) -> bool {
        self.options.implied_dirs_enabled()
    }

    pub(super) const fn mkpath_enabled(&self) -> bool {
        self.options.mkpath_enabled()
    }

    pub(super) const fn prune_empty_dirs_enabled(&self) -> bool {
        self.options.prune_empty_dirs_enabled()
    }

    pub(super) const fn omit_dir_times_enabled(&self) -> bool {
        self.options.omit_dir_times_enabled()
    }

    pub(super) const fn omit_link_times_enabled(&self) -> bool {
        self.options.omit_link_times_enabled()
    }

    fn parent_relative_to_destination<'p>(&self, parent: &'p Path) -> Option<&'p Path> {
        parent
            .strip_prefix(self.destination_root())
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
    }

    /// Is this symlink, which stands at the destination root, the operator's
    /// own and therefore followable?
    ///
    /// Unix delegates to the single owner of the trust rule in `fast_io`. Other
    /// platforms have no uid to consult and pin nothing, so the answer is
    /// whether the run has entered the root: after that rsync works in `.` and
    /// never looks at the link again.
    ///
    /// upstream: main.c:807-813 - `change_dir(dest_path, CD_NORMAL)`.
    #[cfg(unix)]
    fn trusts_root_symlink(&self, metadata: &fast_io::EntryMetadata) -> bool {
        fast_io::symlink_owner_is_trusted(metadata.uid())
    }

    #[cfg(not(unix))]
    fn trusts_root_symlink(&self, _metadata: &fast_io::EntryMetadata) -> bool {
        self.entered_root().is_some()
    }

    /// Whether a symlink occupying one destination path level is followed
    /// rather than deleted and recreated as a real directory.
    ///
    /// Upstream reaches this decision from three separate places, and each
    /// grants the follow on its own:
    ///
    /// - `--keep-dirlinks`: `generator.c:2635` stats the entry with
    ///   `gen_entry_stat(.., keep_dirlinks && is_dir)`, which FOLLOWS, so a
    ///   symlink to a directory reports `FT_DIR` and never reaches the
    ///   `delete_item(.., DEL_FOR_DIR)` at `generator.c:2277`. The same call
    ///   passes `keep_dirlinks && is_dir`, so a sender *file* of that name
    ///   still lstats and still replaces the symlink.
    /// - The destination root: `util1.c:1435` `change_dir()` resolves the
    ///   operator's own destination argument and `fchdir`s to it, independent
    ///   of `--keep-dirlinks`. Trust here is ownership, not location - uid 0 or
    ///   our euid is the admin's own `/backup -> /mnt/disk` layout; any other
    ///   uid raced the component and stays refused. `--insecure-links` takes
    ///   upstream's plain `chdir()` arm (`util1.c:1515`), which follows any
    ///   owner's symlink.
    /// - `--relative --no-implied-dirs`: `generator.c:2576-2577` tests the
    ///   parent with `do_stat_at()`, which FOLLOWS. A parent that already
    ///   resolves makes the whole `make_path()` arm dead, so the symlink is
    ///   left in place and the transfer writes through it. That redirection is
    ///   the documented effect of `--no-implied-dirs` - rsync(1) says the
    ///   receiver "updates path/foo/file using the existing path elements,
    ///   which means that the file ends up being created in path/bar". The
    ///   follow is confined: see `symlink_stays_within_destination`.
    ///
    /// The default `--relative` case is deliberately absent: with implied dirs
    /// the parent arrives as its own file-list entry and takes the
    /// unconditional `DEL_FOR_DIR` rule, replacing the symlink with a real
    /// directory. That is the same code path as a plain non-relative copy, so
    /// widening this predicate to all of `--relative` would silently convert
    /// both into follows.
    fn follows_existing_parent_symlink(
        &self,
        parent: &Path,
        existing: &fast_io::EntryMetadata,
    ) -> bool {
        self.keep_dirlinks_enabled()
            || (parent == self.destination_root()
                && (self.trusts_root_symlink(existing)
                    || fast_io::confinement::session_optout_allowed()))
            || (self.relative_paths_enabled()
                && !self.implied_dirs_enabled()
                && self.symlink_stays_within_destination(parent))
    }

    /// Whether an existing symlink standing at `parent` resolves to a location
    /// beneath the destination root.
    ///
    /// The `--no-implied-dirs` follow above is granted by a `do_stat_at()` that
    /// follows, but the directory creation it guards runs through upstream's
    /// confined walk, which follows a relative in-tree symlink
    /// (`syscall.c:3576` `ds_descend`) and refuses an absolute target
    /// (`syscall.c:3568`) or a `..` that climbs above the anchor
    /// (`syscall.c:3511`). Without that second half the follow becomes an
    /// escape: an attacker-planted `dest/A -> /elsewhere` would redirect the
    /// whole implied-parent chain outside the tree.
    ///
    /// A link that does not resolve is not followed - there is nothing to write
    /// through, and refusing is the conservative half of the rule.
    fn symlink_stays_within_destination(&self, parent: &Path) -> bool {
        let (Ok(root), Ok(target)) = (
            fs::canonicalize(self.destination_root()),
            fs::canonicalize(parent),
        ) else {
            return false;
        };
        target.starts_with(&root)
    }

    /// Removes a non-directory occupying a level where a directory must exist.
    ///
    /// upstream: `generator.c:2740-2743` `recv_generator()` - a directory entry
    /// that finds a non-directory in its place runs `delete_item(fname, ..,
    /// del_opts | DEL_FOR_DIR)` and carries on. `--force` contributes only
    /// `DEL_RECURSE` (`generator.c:2478`), which governs recursing into a
    /// non-empty *directory*, so clearing a non-directory is unconditional.
    /// Callers reach this only after establishing that `existing` is not a
    /// directory.
    fn clear_obstructing_non_directory(
        &mut self,
        parent: &Path,
        existing: &fast_io::EntryMetadata,
    ) -> Result<(), LocalCopyError> {
        let relative = self.parent_relative_to_destination(parent);
        self.force_remove_destination(parent, relative, existing)
    }

    /// Dry-run replacement policy: clear the obstruction (logically) and either
    /// allow creation (Ok) or synthesize a "NotFound" error.
    fn replace_parent_entry_dry_run(
        &mut self,
        parent: &Path,
        existing: &fast_io::EntryMetadata,
        allow_creation: bool,
    ) -> Result<(), LocalCopyError> {
        if allow_creation {
            return self.clear_obstructing_non_directory(parent, existing);
        }
        self.replace_parent_entry_forbidden(parent, existing)
    }

    /// Creation policy when creation is allowed and side effects are real
    /// (non-dry-run): clear the obstruction, create the directory, and register
    /// progress.
    fn replace_parent_entry_create(
        &mut self,
        parent: &Path,
        existing: &fast_io::EntryMetadata,
    ) -> Result<(), LocalCopyError> {
        self.clear_obstructing_non_directory(parent, existing)?;
        fs::create_dir_all(parent)
            .map_err(|error| LocalCopyError::io("create parent directory", parent, error))?;
        self.register_progress();
        Ok(())
    }

    /// Policy when creation is forbidden: replace destination and always return
    /// the synthesized "NotFound" IO error (mirroring upstream behavior).
    fn replace_parent_entry_forbidden(
        &mut self,
        parent: &Path,
        existing: &fast_io::EntryMetadata,
    ) -> Result<(), LocalCopyError> {
        if self.force_replacements_enabled() {
            let relative = self.parent_relative_to_destination(parent);
            self.force_remove_destination(parent, relative, existing)?;
            Err(LocalCopyError::io(
                "create parent directory",
                parent.to_path_buf(),
                io::Error::from(io::ErrorKind::NotFound),
            ))
        } else {
            Err(LocalCopyError::invalid_argument(
                LocalCopyArgumentError::ReplaceNonDirectoryWithDirectory,
            ))
        }
    }

    /// Lists the destination-tree directories that must exist before `parent`
    /// can, ordered outermost first and excluding `parent` itself.
    ///
    /// Empty when `parent` lies outside the destination root: that prefix is
    /// the operator's own `--mkpath` argument rather than a path derived from
    /// the transferred names, and keeps its single-step handling.
    fn destination_ancestors(&self, parent: &Path) -> Vec<PathBuf> {
        let root = self.destination_root();
        let Ok(relative) = parent.strip_prefix(root) else {
            return Vec::new();
        };

        let mut ancestors = Vec::new();
        let mut current = root.to_path_buf();
        if current != parent {
            ancestors.push(current.clone());
        }
        for component in relative.components() {
            current.push(component);
            if current == parent {
                break;
            }
            ancestors.push(current.clone());
        }
        ancestors
    }

    /// Ensures the parent directory exists, creating it if `--implied-dirs` or
    /// `--mkpath` is enabled, or replacing a non-directory obstacle when
    /// `--force` is set.
    ///
    /// Each destination-tree level is decided on its own, outermost first.
    /// upstream: `generator.c:2740-2743` `recv_generator()` receives every
    /// implied parent as its own file-list entry, so an in-the-way
    /// non-directory is found at the level that holds it. Resolving the whole
    /// path in one step would instead traverse such a level, and a symlink
    /// there would place the new directories wherever it points - outside the
    /// destination tree.
    /// Prepares the directory that is to hold `destination`.
    ///
    /// Under `--relative --no-implied-dirs` a parent the copy may neither
    /// replace nor walk through - a non-directory, or a symlink that leaves the
    /// destination - is upstream's per-entry failure, not the end of the run:
    /// the generator's stat of the parent decides whether `make_path()` runs
    /// (and fails), and the entry's own stat then fails through the same
    /// confined walk. Both are reported as `rsyserr()` lines and the entry is
    /// skipped, so the copy finishes with `RERR_PARTIAL`.
    ///
    /// With implied directories a parent the confined walk refuses is that
    /// directory's own failure, reported once; the entries below it are
    /// skipped without another line.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2096-2110` - `do_stat_at(dn)`, then `make_path()` and
    ///   `recv_generator: mkdir %s failed`
    /// - `generator.c:2272-2286` - the implied directory's failed `mkdir`
    /// - `generator.c:2689-2703` - `recv_generator: failed to stat %s`
    pub(super) fn prepare_entry_parent(
        &mut self,
        destination: &Path,
    ) -> Result<EntryParent, LocalCopyError> {
        let Some(parent) = destination.parent() else {
            return Ok(EntryParent::Ready);
        };
        let Err(error) = self.prepare_parent_directory(parent) else {
            return Ok(EntryParent::Ready);
        };
        if self.is_unusable_relative_parent(&error) {
            let parent_reported = self.report_unusable_relative_parent(parent);
            let cause = self.confined_probe(destination, false);
            #[cfg(all(test, unix))]
            run_after_refused_parent();
            return match cause {
                Some(cause) => Ok(EntryParent::Refused(
                    fast_io::refusal_errno::reported_refusal(&cause).unwrap_or(cause),
                )),
                None if parent_reported => Ok(EntryParent::Reported),
                None => Err(error),
            };
        }
        if self.report_refused_parent(&error) {
            return Ok(EntryParent::Reported);
        }
        Err(error)
    }

    /// The directory level the confined walk refused, when `error` is such a
    /// refusal, with the walk's own error.
    fn refused_parent_level(error: &LocalCopyError) -> Option<(&Path, &io::Error)> {
        match error.kind() {
            LocalCopyErrorKind::Io { path, source, .. } if fast_io::is_symlink_refusal(source) => {
                Some((path, source))
            }
            _ => None,
        }
    }

    /// Reports the failed `mkdir` of an implied parent directory the confined
    /// walk refused. Later entries below the same directory add no line.
    /// Returns `false`, without a report, for any other `error`.
    ///
    /// upstream: `generator.c:2272-2286` - the implied directory is its own
    /// file-list entry; its `mkdir` fails and `skipping_dir_contents` drops
    /// everything below it.
    pub(crate) fn report_refused_parent(&mut self, error: &LocalCopyError) -> bool {
        let Some((level, cause)) = Self::refused_parent_level(error) else {
            return false;
        };
        if self.refused_parents.insert(level.to_path_buf()) {
            let what = format!(
                "recv_generator: mkdir {} failed",
                super::executor::full_fname(level)
            );
            super::executor::report_generator_failure(self, &what, cause);
            logging::escape::eprint_terminal_fmt(format_args!(
                "*** Skipping any contents from this failed directory ***"
            ));
        }
        true
    }

    /// Whether `error` is a `--relative --no-implied-dirs` parent the copy may
    /// neither replace nor walk through, which upstream treats as a per-entry
    /// failure rather than the end of the run.
    fn is_unusable_relative_parent(&self, error: &LocalCopyError) -> bool {
        self.relative_paths_enabled()
            && !self.implied_dirs_enabled()
            && (Self::refused_parent_level(error).is_some()
                || matches!(
                    error.kind(),
                    LocalCopyErrorKind::InvalidArgument(
                        LocalCopyArgumentError::ReplaceNonDirectoryWithDirectory
                    )
                ))
    }

    /// The failure of a directory entry below an unusable `--no-implied-dirs`
    /// parent, or `None` when `error` is not that case and stands as it is.
    ///
    /// upstream: `generator.c:2153-2154` stats the directory through the
    /// confined walk, and the `mkdir` that follows fails the same way
    /// (`generator.c:2309-2323`). Its parent's `make_path()` runs, and is
    /// reported first, only when the parent's own following stat fails.
    pub(crate) fn unusable_parent_cause(
        &mut self,
        error: &LocalCopyError,
        destination: &Path,
    ) -> Option<io::Error> {
        if !self.is_unusable_relative_parent(error) {
            return None;
        }
        if let Some(parent) = destination.parent() {
            self.report_unusable_relative_parent(parent);
        }
        self.confined_probe(destination, false)
    }

    /// Stats `path` through the confined walk the receiver uses, following its
    /// final component when `follow` is set; returns the failure, if any.
    #[cfg(unix)]
    fn confined_probe(&self, path: &Path, follow: bool) -> Option<io::Error> {
        let root = self.destination_root();
        let sandbox = fast_io::DirSandbox::open_root(root).ok();
        let relative = path.strip_prefix(root).unwrap_or(path);
        let outcome = if follow {
            fast_io::stat_via_sandbox_or_fallback(sandbox.as_ref(), root, relative, path)
        } else {
            fast_io::lstat_via_sandbox_or_fallback(sandbox.as_ref(), root, relative, path)
        };
        outcome.err()
    }

    /// Off Unix there is no confined walk to consult.
    #[cfg(not(unix))]
    fn confined_probe(&self, _path: &Path, _follow: bool) -> Option<io::Error> {
        None
    }

    /// Reports the failed `make_path()` of an unusable `--no-implied-dirs`
    /// parent, probed through the confined walk the receiver uses. Returns
    /// `false` when the probe succeeds, so that nothing is wrong with the
    /// parent itself.
    ///
    /// A parent that is itself a dangling symlink is not reported either:
    /// `make_path()` takes the `EEXIST` of its `mkdir` for an existing
    /// directory unless the name resolves to something else
    /// (`util1.c:242-252`), and returns success.
    ///
    /// upstream: `generator.c:2076-2111` - the check runs for the first of
    /// consecutive entries with the same `parent_dirname`, so one directory
    /// is reported once.
    fn report_unusable_relative_parent(&mut self, parent: &Path) -> bool {
        if self.refused_parents.contains(parent) {
            return true;
        }
        let parent_error = self.confined_probe(parent, true).filter(|error| {
            error.kind() != io::ErrorKind::NotFound || self.confined_probe(parent, false).is_some()
        });
        if let Some(error) = &parent_error {
            self.refused_parents.insert(parent.to_path_buf());
            let what = format!(
                "recv_generator: mkdir {} failed",
                super::executor::full_fname(parent)
            );
            let shown = fast_io::refusal_errno::reported_refusal(error);
            super::executor::report_generator_failure(self, &what, shown.as_ref().unwrap_or(error));
        }
        parent_error.is_some()
    }

    /// The refusal of `destination`'s parent that keeps `--existing` from
    /// skipping an entry whose parent is pending.
    ///
    /// upstream: `generator.c:2165-2178` - `--existing` skips an entry only when
    /// its stat failed with `ENOENT`. Behind a refused parent it failed with
    /// `ELOOP`, so the creation is tried and its failure reported. A dry run
    /// creates nothing and reports nothing.
    pub(in crate::local_copy) fn refused_pending_parent(
        &self,
        destination: &Path,
    ) -> Option<io::Error> {
        if !self.existing_only_enabled() || self.mode.is_dry_run() {
            return None;
        }
        fast_io::destination_at::symlink_metadata_secure(destination.parent()?)
            .err()
            .filter(fast_io::is_symlink_refusal)
    }

    /// Returns whether an ancestor of `destination` not yet prepared this run is
    /// missing, or is a non-directory that
    /// [`prepare_parent_directory`](Self::prepare_parent_directory) will replace.
    ///
    /// The entry then counts as missing without a stat. upstream: each parent
    /// is its own earlier flist entry, so a real run has already replaced it
    /// before `recv_generator()` stats the leaf, and a dry run marks it
    /// `dry_missing_dir` and skips the stat (generator.c:2057-2067, :2283).
    /// Only levels at or below the destination root count: the prefix above it
    /// is the operator's own path, entered once by `change_dir()` and never a
    /// file-list entry (main.c `get_local_name()`).
    pub(in crate::local_copy) fn entry_parent_pending(&self, destination: &Path) -> bool {
        let Some(parent) = destination.parent() else {
            return false;
        };
        if self.below_dry_missing_dir(destination) {
            return true;
        }
        if parent.as_os_str().is_empty()
            || !parent.starts_with(self.destination_root())
            || self.verified_parents.contains_key(parent)
        {
            return false;
        }
        self.destination_ancestors(parent)
            .iter()
            .map(PathBuf::as_path)
            .chain(std::iter::once(parent))
            .filter(|component| !self.verified_parents.contains_key(*component))
            .any(
                |component| match fast_io::destination_at::symlink_metadata_secure(component) {
                    Ok(existing) => !self.is_usable_parent(component, &existing),
                    // upstream: generator.c:2153-2154 + 1884 - a refused stat
                    // reads as a missing directory.
                    Err(error) => {
                        error.kind() == io::ErrorKind::NotFound
                            || fast_io::is_symlink_refusal(&error)
                    }
                },
            )
    }

    /// Remembers `directory` as one a dry run would have created, unless it
    /// lies below the one already remembered.
    ///
    /// `--relative` parents are not remembered: they are prepared one by one.
    ///
    /// upstream: generator.c:2281-2285
    pub(in crate::local_copy) fn note_dry_missing_dir(&mut self, directory: &Path) {
        if self.mode.is_dry_run()
            && !self.relative_paths_enabled()
            && !self.below_dry_missing_dir(directory)
        {
            self.dry_missing_dir = Some(directory.to_path_buf());
        }
    }

    /// Whether `destination` lies below a directory the dry run did not create.
    ///
    /// upstream: generator.c:2057 `is_below(file, dry_missing_dir)`
    pub(in crate::local_copy) fn below_dry_missing_dir(&self, destination: &Path) -> bool {
        self.dry_missing_dir.as_deref().is_some_and(|missing| {
            destination
                .parent()
                .is_some_and(|parent| parent.starts_with(missing))
        })
    }

    /// Whether `existing`, found at the directory level `parent`, serves as
    /// that directory: it is one, or it is a symlink to one that is followed
    /// here.
    ///
    /// upstream: `flist.c:538-543` `link_stat()` - a follow that fails keeps
    /// the `lstat`, so a dangling link is an obstruction like any other.
    pub(in crate::local_copy) fn is_usable_parent(
        &self,
        parent: &Path,
        existing: &fast_io::EntryMetadata,
    ) -> bool {
        let file_type = existing.file_type();
        file_type.is_dir()
            || (file_type.is_symlink()
                && self.follows_existing_parent_symlink(parent, existing)
                && fast_io::destination_at::metadata_secure(parent)
                    .is_ok_and(|target| target.is_dir()))
    }

    /// Records a directory entered before the transfer as a verified parent.
    ///
    /// upstream: main.c:919-922 - the receiver writes a single-file
    /// destination from inside the parent `change_dir#3` entered, so that
    /// parent is never examined again as a destination-tree level. Without
    /// this, an operator's own symlink there would be judged an obstruction.
    pub(in crate::local_copy) fn record_entered_destination(&mut self, directory: &Path) {
        self.verified_parents.insert(directory.to_path_buf(), None);
    }

    pub(super) fn prepare_parent_directory(&mut self, parent: &Path) -> Result<(), LocalCopyError> {
        if parent.as_os_str().is_empty() {
            return Ok(());
        }

        for ancestor in self.destination_ancestors(parent) {
            self.prepare_directory_component(&ancestor)?;
        }
        self.prepare_directory_component(parent)
    }

    /// Ensures one directory level exists, applying the replacement policy to
    /// whatever currently occupies it.
    fn prepare_directory_component(&mut self, parent: &Path) -> Result<(), LocalCopyError> {
        // Fast path: skip stat if this parent was already verified as a directory.
        // With 10K files in one directory, this avoids 9,999 redundant statx calls.
        if self.verified_parents.contains_key(parent) {
            return Ok(());
        }

        // upstream: main.c:802 get_local_name() - the destination argument's own
        // missing leading directories are only materialised when --mkpath is set
        // (`make_path(dest_path, ...)`); without it a missing parent prefix makes
        // the transfer fail (ENOENT) rather than being auto-created. Source-relative
        // subdirs created UNDER an existing destination root during recursion are a
        // separate concern governed by --implied-dirs (main.c:882 do_mkdir of the
        // dest root + generator.c dir creation). Distinguish the two by whether the
        // parent lies at/below the destination root: a parent strictly above the
        // root is the destination arg's leading prefix and needs --mkpath.
        let parent_within_root = parent.starts_with(self.destination_root());
        let allow_creation =
            self.mkpath_enabled() || (self.implied_dirs_enabled() && parent_within_root);
        let result = if self.mode.is_dry_run() {
            match fast_io::destination_at::symlink_metadata_secure(parent) {
                Ok(existing) if self.is_usable_parent(parent, &existing) => Ok(()),
                Ok(existing) => {
                    self.replace_parent_entry_dry_run(parent, &existing, allow_creation)
                }
                // upstream: generator.c:2153-2154 - a refused stat reads as a
                // missing directory, and the dry run's `mkdir` never runs. The
                // level is not a verified directory, so it is not cached.
                Err(error) if fast_io::is_symlink_refusal(&error) => return Ok(()),
                // upstream: main.c:898 - `do_mkdir()` returns 0 under `dry_run`
                // (syscall.c:2588 `do_mkdir()`: `if (dry_run) return 0;`), so the destination
                // directory and every subdir the transfer creates never fail a
                // dry run, independent of --implied-dirs. In dry-run mode the
                // physical mkdir is elided, so a missing parent at or below the
                // destination root mirrors what a real run would have
                // materialised (the root via ensure_destination_directory, its
                // subdirs during recursion). A parent strictly above the root is
                // the destination arg's leading prefix, which still needs
                // --mkpath (or --relative) exactly as a real run would.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if allow_creation || parent_within_root || self.relative_paths_enabled() {
                        Ok(())
                    } else {
                        Err(LocalCopyError::io(
                            "create parent directory",
                            parent.to_path_buf(),
                            error,
                        ))
                    }
                }
                Err(error) => Err(LocalCopyError::io(
                    "inspect existing destination",
                    parent.to_path_buf(),
                    error,
                )),
            }
        } else if allow_creation {
            match fast_io::destination_at::symlink_metadata_secure(parent) {
                Ok(existing) if self.is_usable_parent(parent, &existing) => Ok(()),
                Ok(existing) => self.replace_parent_entry_create(parent, &existing),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir_all(parent).map_err(|error| {
                        LocalCopyError::io("create parent directory", parent, error)
                    })?;
                    self.register_progress();
                    Ok(())
                }
                Err(error) => Err(LocalCopyError::io(
                    "create parent directory",
                    parent.to_path_buf(),
                    error,
                )),
            }
        } else {
            match fast_io::destination_at::symlink_metadata_secure(parent) {
                Ok(existing) if self.is_usable_parent(parent, &existing) => Ok(()),
                Ok(existing) => self.replace_parent_entry_forbidden(parent, &existing),
                // upstream: generator.c:2576-2580 - with `--no-implied-dirs`
                // the implied parent dirs are absent from the flist, but under
                // `relative_paths && !implied_dirs` recv_generator() still
                // materializes a missing leading dir on demand via
                // `make_path(fname, MKP_DROP_NAME | ...)`. The dir is created
                // with default attributes (no source-attr mirroring); that
                // suppression happens in retouch_relative_implied_dirs, which
                // is already gated on implied_dirs_enabled(). Outside
                // --relative mode there are no implied dirs, so a missing
                // parent remains an error, matching upstream.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if self.relative_paths_enabled() {
                        fs::create_dir_all(parent).map_err(|error| {
                            LocalCopyError::io("create parent directory", parent, error)
                        })?;
                        self.register_progress();
                        Ok(())
                    } else {
                        Err(LocalCopyError::io(
                            "create parent directory",
                            parent.to_path_buf(),
                            error,
                        ))
                    }
                }
                Err(error) => Err(LocalCopyError::io(
                    "create parent directory",
                    parent.to_path_buf(),
                    error,
                )),
            }
        };

        if result.is_ok() {
            // Insert with an unresolved device id; the FICLONE fast path fills
            // it in on the first sibling file that needs it.
            self.verified_parents.insert(parent.to_path_buf(), None);
        }
        result
    }

    /// Returns whether `source` shares a filesystem with `destination`, reusing
    /// the verified-parent device cache so sibling files in one directory do
    /// not each re-`statx` the parent directory.
    ///
    /// The parent's device id is invariant across siblings and was already
    /// verified to exist by [`prepare_parent_directory`](Self::prepare_parent_directory)
    /// this transfer, so it is memoized rather than re-resolved per file.
    /// Delegates the comparison to [`same_filesystem`]; returns `None` when
    /// either device id is unavailable so the FICLONE fast path still attempts
    /// the reflink and falls back on `EXDEV`.
    #[cfg(target_os = "linux")]
    pub(super) fn same_filesystem_as_source(
        &mut self,
        source: &Path,
        source_metadata: &fs::Metadata,
        destination: &Path,
    ) -> Option<bool> {
        let parent = destination.parent()?;
        let parent_device = cached_parent_device(&mut self.verified_parents, parent);
        same_filesystem(source, source_metadata, parent_device)
    }
}
