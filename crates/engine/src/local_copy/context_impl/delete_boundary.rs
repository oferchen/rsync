/// Directory entry a delete pass visits `relative` as, for `f_name_cmp` order.
fn delete_order_key(relative: Option<&Path>) -> protocol::flist::FileEntry {
    let name = relative.unwrap_or_else(|| Path::new("."));
    protocol::flist::FileEntry::new_directory(name.to_path_buf(), 0o755)
}

/// A directory the operands list with contents, for `set_delete_pass_dirs`.
#[cfg(unix)]
pub(super) struct DeletePassDir {
    /// Its name below the destination root; empty for the root itself.
    pub(super) name: PathBuf,
    /// Upstream's `FLAG_TOP_DIR`: a command-line directory.
    pub(super) top_dir: bool,
    /// Its device in the destination, see `pass_dir_device`.
    pub(super) device: Option<u64>,
    /// Upstream's `IOERR_GENERAL` while listing it in the source.
    pub(super) read_error: bool,
}

/// The `--one-file-system` rule of the delete pass.
impl CopyContext<'_> {
    /// Records whether `sources` are walked in another order than that of the
    /// one sorted list upstream builds from them. Named operands are sorted
    /// before the walk; other shapes keep their command-line order.
    #[cfg(unix)]
    pub(super) fn set_operands_out_of_list_order(&mut self, sources: &[SourceSpec]) {
        self.operands_out_of_list_order = sources.len() > 1
            && (self.sender_options().relative_paths_enabled()
                || sources.iter().any(SourceSpec::copy_contents));
    }

    /// Records that `destination` receives the contents of a command-line
    /// directory, so its filesystem opens to the delete pass. Must be called
    /// before the directory is created: one this run makes is treated apart.
    ///
    /// upstream: flist.c:3005-3007 marks the operand FLAG_TOP_DIR.
    #[cfg(unix)]
    pub(super) fn note_delete_top_dir(&mut self, destination: &Path) {
        if !self.one_file_system_enabled() || self.options.delete_timing().is_none() {
            return;
        }
        if self.operands_out_of_list_order {
            self.delete_devices = None;
            self.delete_walk_devices = None;
        }
        let created = self.delete_created_dirs.contains(destination)
            || self.delete_dir_device(destination).is_none();
        self.delete_top_dirs
            .entry(destination.to_path_buf())
            .or_insert(created);
    }

    /// No device ids to compare: the delete pass is not bounded here.
    #[cfg(not(unix))]
    pub(super) fn note_delete_top_dir(&mut self, _destination: &Path) {}

    /// Records the destination of a command-line directory that lies below an
    /// earlier one, whose walk covers it. The walk reaches it in list order, so
    /// the pass goes on from the filesystem it is on. Must be called before the
    /// first walk.
    ///
    /// upstream: flist.c:3631 merges the flags of a directory listed twice.
    #[cfg(unix)]
    pub(super) fn note_covered_delete_top_dir(&mut self, destination: &Path) {
        let created = self.delete_dir_device(destination).is_none();
        self.delete_top_dirs
            .insert(destination.to_path_buf(), created);
    }

    /// Records a directory below an operand that this run is about to create.
    /// Must be called before it is created.
    ///
    /// upstream: generator.c:1952-1953 gives every created directory the
    /// device the pass is on, not only a command-line one.
    #[cfg(unix)]
    pub(super) fn note_delete_created_dir(&mut self, destination: &Path) {
        if self.one_file_system_enabled()
            && self.options.delete_timing().is_some()
            && !self.delete_top_dirs.contains_key(destination)
            && self.delete_dir_device(destination).is_none()
        {
            self.delete_created_dirs.insert(destination.to_path_buf());
        }
    }

    /// No device ids to compare: the delete pass is not bounded here.
    #[cfg(not(unix))]
    pub(super) fn note_delete_created_dir(&mut self, _destination: &Path) {}

    /// Whether the device to make room on must be read from a replay of the
    /// delete pass (`set_delete_pass_dirs`) rather than from the walk, which
    /// visits the operands one after the other. `--delete-before` has passed
    /// over all of them before the first entry; a pass during the walk is only
    /// out of step when the operands are not in list order. A single operand
    /// opens a single filesystem, so there the walk always knows.
    #[cfg(unix)]
    pub(super) fn replays_delete_pass(&self) -> bool {
        self.one_file_system_enabled()
            && self.multi_source
            && match self.options.delete_timing() {
                Some(DeleteTiming::Before) => true,
                Some(DeleteTiming::During | DeleteTiming::Delay) => self.operands_out_of_list_order,
                Some(DeleteTiming::After) | None => false,
            }
    }

    /// Whether a source read error anywhere is known before the first deletion:
    /// the whole file list is, unless incremental recursion sends it in parts
    /// and the pass is decided during the walk.
    pub(super) fn delete_pass_knows_read_errors(&self) -> bool {
        matches!(
            self.options.delete_timing(),
            Some(DeleteTiming::Before | DeleteTiming::After)
        ) || !self.inc_recurse_enabled()
    }

    /// Whether a source read error can reach upstream's delete pass before the
    /// pass reaches the directory it lies in, because the generator waits for
    /// the receiver on the way and takes in further file lists meanwhile. The
    /// error then counts from the start here.
    ///
    /// With hard links to keep, upstream waits for 500 entries before each list
    /// (generator.c:2858-2864). With `--remove-source-files` it waits once 50
    /// files are under way, or 10 from 128 KiB on (generator.c:2411-2412,
    /// io.c:1371-1386), but not in a dry run. Below these limits rsync deletes
    /// more than this copy. It does not wait with `--delay-updates` either, but
    /// that turns incremental recursion off (compat.c:176-178), so there every
    /// error is known first.
    pub(super) const fn read_errors_arrive_early(&self) -> bool {
        self.options.hard_links_enabled()
            || (self.options.remove_source_files_enabled() && !self.mode.is_dry_run())
    }

    /// Ends the delete pass at the directory `name`, below the destination
    /// root, unless it ends at an earlier one already. Used for a source read
    /// error that upstream meets no later than the pass reaches `name`, but the
    /// walk only after it.
    ///
    /// upstream: generator.c:339-347.
    pub(super) fn stop_delete_pass_at(&mut self, name: &Path) {
        let key = delete_order_key(non_empty_path(name));
        let earlier = self
            .delete_pass_stop
            .as_ref()
            .is_none_or(|stop| protocol::flist::compare_file_entries(&key, stop).is_lt());
        if earlier {
            self.delete_pass_stop = Some(key);
        }
    }

    /// Runs `list`, which reads the source directory copied to `destination`.
    /// A general I/O error in it ends the delete pass at that directory where
    /// the error arrives with its contents: the directories that sort ahead of
    /// it are still swept, even if the walk comes to them later.
    ///
    /// Where read errors arrive early, the error stops every later deletion.
    ///
    /// upstream: flist.c:3079-3081 sends `io_error` with each file list;
    /// generator.c:339-347 tests it for each directory.
    pub(super) fn listing_source_dir<T>(
        &mut self,
        destination: &Path,
        list: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let failed_before = std::mem::replace(&mut self.walk_io_error, false);
        let listed = list(self);
        let arrives_in_order =
            !self.delete_pass_knows_read_errors() && !self.read_errors_arrive_early();
        if self.walk_io_error
            && arrives_in_order
            && !self.options.ignore_errors_enabled()
            && let Ok(name) = destination.strip_prefix(self.destination_root())
        {
            let name = name.to_path_buf();
            self.stop_delete_pass_at(&name);
            self.walk_io_error = false;
        }
        self.walk_io_error |= failed_before;
        listed
    }

    /// Replays the delete pass over `dirs`, every directory the operands list
    /// with contents, and keeps the device it is on after each. Must be called
    /// before anything is transferred.
    ///
    /// A read error ends the pass, and the boundary stays where it is. One
    /// known from the start leaves nothing to replay: no directory is entered.
    /// Another is received with the contents of its directory, just before the
    /// pass reaches that directory.
    ///
    /// upstream: generator.c:339-347 returns before generator.c:351-361 moves
    /// `filesystem_dev`.
    ///
    /// upstream: generator.c:2839-2840 runs do_delete_pass() over the whole
    /// sorted list; generator.c:1961-1964 and :2877-2886 visit the same
    /// directories in the same order during the transfer. flist.c:3631 merges
    /// the flags of a directory listed twice.
    #[cfg(unix)]
    pub(super) fn set_delete_pass_dirs(&mut self, dirs: Vec<DeletePassDir>) {
        let Some(root) = self.delete_dir_device(self.destination_root()) else {
            return;
        };
        let errors_count = !self.options.ignore_errors_enabled();
        let known_first =
            self.delete_pass_knows_read_errors() && dirs.iter().any(|dir| dir.read_error);
        if errors_count && known_first {
            self.record_delete_listing_error();
        }
        if !self.deletions_allowed() {
            return;
        }
        let mut dirs: Vec<_> = dirs
            .into_iter()
            .map(|dir| (delete_order_key(non_empty_path(&dir.name)), dir))
            .collect();
        dirs.sort_by(|(a, _), (b, _)| protocol::flist::compare_file_entries(a, b));
        dirs.dedup_by(|(_, later), (_, first)| {
            let same = later.name == first.name;
            first.top_dir |= same && later.top_dir;
            first.read_error |= same && later.read_error;
            same
        });
        // upstream: generator.c:425 finds no such directory before the
        // transfer; generator.c:1961-1962 and :2878-2879 skip FLAG_MISSING_DIR.
        let skips_missing =
            self.mode.is_dry_run() || self.options.delete_timing() == Some(DeleteTiming::Before);
        let mut devices = crate::delete::DeleteDevices::new(root);
        let mut order = Vec::with_capacity(dirs.len());
        for (key, dir) in dirs {
            if errors_count && dir.read_error {
                self.stop_delete_pass_at(&dir.name);
                break;
            }
            if dir.device.is_none() && skips_missing {
                continue;
            }
            // upstream: generator.c:1952-1953 gives a directory it creates the
            // current device.
            let device = dir.device.unwrap_or_else(|| devices.current());
            devices.admits(dir.top_dir, device);
            order.push((key, devices.current()));
        }
        if self.replays_delete_pass() {
            self.delete_pass_replay = Some(order);
        }
    }

    /// The device of the directory at `path` when the delete pass reaches it:
    /// its own, or that of its nearest parent when this run makes it on an
    /// earlier visit. `None` for one that is still missing then.
    #[cfg(unix)]
    pub(super) fn pass_dir_device(&self, path: &Path) -> Option<u64> {
        let device = self.delete_dir_device(path);
        let made_before = self.makes_dirs_on_earlier_visit()
            && !self.mode.is_dry_run()
            && self.options.delete_timing() != Some(DeleteTiming::Before);
        if device.is_some() || !made_before {
            return device;
        }
        path.ancestors()
            .skip(1)
            .find_map(|parent| self.delete_dir_device(parent))
    }

    /// The device the replayed pass is on when it reaches `path`, or `None`
    /// when it is still on the root's or there is no replay.
    #[cfg(unix)]
    fn replayed_device(&self, path: &Path) -> Option<u64> {
        let order = self.delete_pass_replay.as_ref()?;
        let passed = if self.options.delete_timing() == Some(DeleteTiming::Before) {
            order.len()
        } else {
            let name = path.strip_prefix(self.destination_root()).unwrap_or(path);
            let entry = protocol::flist::FileEntry::new_file(name.to_path_buf(), 0, 0o644);
            order.partition_point(|(dir, _)| {
                protocol::flist::compare_file_entries(dir, &entry).is_lt()
            })
        };
        order[..passed].last().map(|(_, device)| *device)
    }

    /// Whether the source read error found ahead of the walk reaches the pass no
    /// later than `destination`. The walk itself may never meet that error: it
    /// leaves out a directory whose merge file cannot be opened.
    ///
    /// upstream: generator.c:339-347.
    fn delete_pass_stops_before(&self, destination: &Path) -> bool {
        self.delete_pass_stop.as_ref().is_some_and(|stop| {
            let name = destination.strip_prefix(self.destination_root()).ok();
            let key = delete_order_key(name.and_then(non_empty_path));
            protocol::flist::compare_file_entries(&key, stop).is_ge()
        })
    }

    /// Applies the `--one-file-system` rule to the next directory of the delete
    /// pass and reports whether its entries may be listed. Without `-x` every
    /// directory is admitted.
    ///
    /// upstream: generator.c:351-361 `delete_in_dir()`.
    #[cfg(unix)]
    pub(super) fn enter_delete_dir(&mut self, destination: &Path) -> bool {
        if self.delete_pass_stops_before(destination) {
            self.delete_blocked_unless(false);
            return false;
        }
        let mut devices = self.delete_devices.take();
        let admitted = self.admit_delete_dir(&mut devices, destination);
        self.delete_devices = devices;
        if !admitted {
            // Another operand may still name this directory itself.
            self.swept_directories.remove(destination);
        }
        admitted
    }

    /// Records that a `--delete-during` or `--delete-delay` walk reached
    /// `destination`, the point at which upstream lists it whether or not this
    /// run puts its deletions off. After a read error upstream lists nothing.
    ///
    /// upstream: generator.c:1961-1964, generator.c:2877-2886; generator.c:339-347.
    #[cfg(unix)]
    pub(super) fn advance_delete_walk(&mut self, destination: &Path) {
        if !self.deletions_allowed() || self.delete_pass_stops_before(destination) {
            return;
        }
        let mut devices = self.delete_walk_devices.take();
        self.admit_delete_dir(&mut devices, destination);
        self.delete_walk_devices = devices;
    }

    /// No device ids to compare: there is nothing to track.
    #[cfg(not(unix))]
    pub(super) fn advance_delete_walk(&mut self, _destination: &Path) {}

    /// Whether a directory this run creates is on disk by the time the pass
    /// reaches it: incremental recursion with directory times to keep makes it
    /// on an earlier visit.
    ///
    /// upstream: generator.c:1856-1872.
    #[cfg(unix)]
    fn makes_dirs_on_earlier_visit(&self) -> bool {
        self.inc_recurse_enabled()
            && self.metadata_options().times()
            && !self.omit_dir_times_enabled()
    }

    /// Moves `devices` to `destination` when the rule admits it.
    #[cfg(unix)]
    fn admit_delete_dir(
        &self,
        devices: &mut Option<crate::delete::DeleteDevices>,
        destination: &Path,
    ) -> bool {
        if !self.one_file_system_enabled() {
            return true;
        }
        // Looked up for the first directory only: this runs for every one.
        if devices.is_none() {
            let Some(root) = self.delete_dir_device(self.destination_root()) else {
                return true;
            };
            *devices = Some(crate::delete::DeleteDevices::new(root));
        }
        let timing = self.options.delete_timing().unwrap_or(DeleteTiming::During);
        let top_dir = self.delete_top_dirs.get(destination).copied();
        let created = top_dir == Some(true) || self.delete_created_dirs.contains(destination);
        // upstream: generator.c:425 do_delete_pass() finds no such directory
        // before the transfer, and FLAG_MISSING_DIR skips it in a dry run.
        if created && (self.mode.is_dry_run() || matches!(timing, DeleteTiming::Before)) {
            return false;
        }
        let device = if created
            && !self.makes_dirs_on_earlier_visit()
            && !matches!(timing, DeleteTiming::After)
        {
            // upstream: generator.c:1952-1953 - a directory made on this visit
            // takes the device the pass is on.
            None
        } else {
            match self.delete_dir_device(destination) {
                Some(device) => Some(device),
                None => return true,
            }
        };
        devices.as_mut().is_none_or(|devices| {
            let device = device.unwrap_or_else(|| devices.current());
            devices.admits(top_dir.is_some(), device)
        })
    }

    /// No device ids to compare: every directory before a read error is
    /// admitted.
    #[cfg(not(unix))]
    pub(super) fn enter_delete_dir(&mut self, destination: &Path) -> bool {
        !self.delete_blocked_unless(!self.delete_pass_stops_before(destination))
    }

    /// The device an entry must be on to be deleted under `-x`: that of the
    /// directory the pass is in, or was last in when `--delete-delay` replays.
    /// `None` without `-x`.
    ///
    /// upstream: `filesystem_dev`, read by flist.c:1719 for FLAG_MOUNT_DIR.
    #[cfg(unix)]
    pub(super) fn delete_pass_device(&self) -> Option<u64> {
        if !self.one_file_system_enabled() {
            return None;
        }
        self.delete_devices.as_ref().map_or_else(
            || self.delete_dir_device(self.destination_root()),
            |devices| Some(devices.current()),
        )
    }

    /// No device ids to compare: nothing is a mount point.
    #[cfg(not(unix))]
    pub(super) fn delete_pass_device(&self) -> Option<u64> {
        None
    }

    /// The boundary for what lies inside the extraneous entries of
    /// `destination`. A `--delete-delay` replay runs after the pass has gone on
    /// to other directories; see `MountBoundary::within`.
    pub(super) fn removal_boundary(
        &self,
        destination: &Path,
    ) -> Option<crate::delete::MountBoundary> {
        let boundary = crate::delete::MountBoundary::new(self.delete_pass_device()?);
        #[cfg(unix)]
        if self.options.delete_timing() == Some(DeleteTiming::Delay) {
            return Some(boundary.within(self.delete_dir_device(destination)));
        }
        let _ = destination;
        Some(boundary)
    }

    /// The boundary for what lies inside `path`, removed outside the pass: a
    /// directory in the way of another file type, or a missing argument. With
    /// `-x` no mount inside `path` is entered; `path` itself is not judged here.
    /// `None` without `-x`, before any lookup.
    pub(super) fn make_room_boundary(&self, path: &Path) -> Option<crate::delete::MountBoundary> {
        let boundary = crate::delete::MountBoundary::new(self.make_room_device(path)?);
        #[cfg(unix)]
        let boundary = boundary.within(self.delete_dir_device(path));
        Some(boundary)
    }

    /// The device an entry must be on to be removed at `path`, outside the pass:
    /// from a directory in the way of another file type, or for
    /// `--delete-missing-args`. `None` without `-x`.
    ///
    /// Upstream has the one `filesystem_dev`, so the answer is the directory
    /// the delete pass was in last: for a pass during the walk the entry's own
    /// directory or the last one listed before it, for `--delete-before` the
    /// last one of the whole list, and for `--delete-after` or `--force` alone
    /// the destination root.
    ///
    /// upstream: delete.c:109 `delete_dir_contents()` lists through
    /// `get_dirlist()`, whose flist.c:1719 test reads `filesystem_dev`; its
    /// callers are generator.c:1790, :2190 and :2525.
    #[cfg(unix)]
    pub(super) fn make_room_device(&self, path: &Path) -> Option<u64> {
        if !self.one_file_system_enabled() {
            return None;
        }
        let pass = if self.delete_pass_replay.is_some() {
            self.replayed_device(path)
        } else {
            let devices = match self.options.delete_timing() {
                Some(DeleteTiming::Before) => self.delete_devices.as_ref(),
                Some(DeleteTiming::During | DeleteTiming::Delay) => {
                    self.delete_walk_devices.as_ref()
                }
                Some(DeleteTiming::After) | None => None,
            };
            devices.map(crate::delete::DeleteDevices::current)
        };
        pass.or_else(|| self.delete_dir_device(self.destination_root()))
    }

    /// No device ids to compare: nothing is a mount point.
    #[cfg(not(unix))]
    pub(super) fn make_room_device(&self, _path: &Path) -> Option<u64> {
        None
    }

    /// The device of a destination directory, or `None` if there is none.
    ///
    /// The lookup starts from the directory the run entered, as the removals
    /// do, so a destination symlink that is swapped during the run cannot give
    /// the device of another tree. `--insecure-links` holds no directory; there
    /// the lookup goes by path.
    ///
    /// upstream: generator.c:425, :1782 - both stats follow a symlink only
    /// under `--keep-dirlinks`; the root was entered with chdir().
    #[cfg(unix)]
    pub(super) fn delete_dir_device(&self, destination: &Path) -> Option<u64> {
        let follow = self.keep_dirlinks_enabled() || destination == self.destination_root();
        let metadata = if follow {
            fast_io::destination_at::metadata(destination)
        } else {
            fast_io::destination_at::symlink_metadata(destination)
        }
        .ok()?;
        if !metadata.is_dir() {
            return None;
        }
        crate::local_copy::overrides::destination_device(destination, &metadata)
    }

    /// Puts a deferred pass into file-list order, on which the `-x` rule
    /// depends, and settles every `--delete-delay` listing before the first
    /// removal, because the replay measures mount points against the last
    /// directory listed. A pass without `-x` is returned as it is.
    ///
    /// upstream: generator.c:414-435 `do_delete_pass()`, and generator.c:386
    /// `remember_delete()` against generator.c:300 `do_delayed_deletions()`.
    #[cfg(unix)]
    fn order_delete_pass(
        &mut self,
        pending: Vec<DeferredDeletion>,
    ) -> Result<Vec<DeferredDeletion>, LocalCopyError> {
        if !self.one_file_system_enabled() {
            return Ok(pending);
        }
        let mut keyed: Vec<_> = pending
            .into_iter()
            .map(|entry| (delete_order_key(entry.relative.as_deref()), entry))
            .collect();
        keyed.sort_by(|(a, _), (b, _)| protocol::flist::compare_file_entries(a, b));
        let decide_first = matches!(self.options.delete_timing(), Some(DeleteTiming::Delay));
        let mut ordered = Vec::with_capacity(keyed.len());
        for (_, mut entry) in keyed {
            if decide_first && entry.decided.is_none() {
                entry.decided = crate::local_copy::executor::decide_deletion(
                    self,
                    &entry.destination,
                    entry.relative.as_deref(),
                    &entry.keep,
                )?;
                if entry.decided.is_none() {
                    continue;
                }
            }
            ordered.push(entry);
        }
        Ok(ordered)
    }

    /// The deferred pass keeps its order where `-x` does not bound it.
    #[cfg(not(unix))]
    fn order_delete_pass(
        &mut self,
        pending: Vec<DeferredDeletion>,
    ) -> Result<Vec<DeferredDeletion>, LocalCopyError> {
        Ok(pending)
    }
}
