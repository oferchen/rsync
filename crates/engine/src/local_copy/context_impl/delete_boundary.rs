/// Directory entry a delete pass visits `relative` as, for `f_name_cmp` order.
#[cfg(unix)]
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
    /// The device of the destination directory, `None` if there is none.
    pub(super) device: Option<u64>,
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

    /// Replays the delete pass over `dirs`, every directory the operands list
    /// with contents, and keeps the device it is on after each. Must be called
    /// before anything is transferred.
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
        let before = self.options.delete_timing() == Some(DeleteTiming::Before);
        let mut dirs: Vec<_> = dirs
            .into_iter()
            .map(|dir| (delete_order_key(non_empty_path(&dir.name)), dir))
            .collect();
        dirs.sort_by(|(a, _), (b, _)| protocol::flist::compare_file_entries(a, b));
        dirs.dedup_by(|(_, later), (_, first)| {
            let same = later.name == first.name;
            first.top_dir |= same && later.top_dir;
            same
        });
        let mut devices = crate::delete::DeleteDevices::new(root);
        let mut order = Vec::with_capacity(dirs.len());
        for (key, dir) in dirs {
            // upstream: generator.c:425 skips a directory not there yet;
            // generator.c:1952-1953 gives one it creates the current device.
            if dir.device.is_none() && before {
                continue;
            }
            let parent_device = || {
                let path = self.destination_root().join(&dir.name);
                path.ancestors()
                    .skip(1)
                    .find_map(|parent| self.delete_dir_device(parent))
            };
            let device = dir
                .device
                .or_else(|| self.makes_dirs_on_earlier_visit().then(parent_device).flatten())
                .unwrap_or_else(|| devices.current());
            devices.admits(dir.top_dir, device);
            order.push((key, devices.current()));
        }
        self.delete_pass_replay = Some(order);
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

    /// Applies the `--one-file-system` rule to the next directory of the delete
    /// pass and reports whether its entries may be listed. Without `-x` every
    /// directory is admitted.
    ///
    /// upstream: generator.c:351-361 `delete_in_dir()`.
    #[cfg(unix)]
    pub(super) fn enter_delete_dir(&mut self, destination: &Path) -> bool {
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
    /// run puts its deletions off.
    ///
    /// upstream: generator.c:1961-1964, generator.c:2877-2886.
    #[cfg(unix)]
    pub(super) fn advance_delete_walk(&mut self, destination: &Path) {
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
        let Some(root) = self.delete_dir_device(self.destination_root()) else {
            return true;
        };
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
        let devices = devices.get_or_insert_with(|| crate::delete::DeleteDevices::new(root));
        let device = device.unwrap_or_else(|| devices.current());
        devices.admits(top_dir.is_some(), device)
    }

    /// No device ids to compare: every directory is admitted.
    #[cfg(not(unix))]
    pub(super) fn enter_delete_dir(&mut self, _destination: &Path) -> bool {
        true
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
    /// upstream: generator.c:425, :1782 - both stats follow a symlink only
    /// under `--keep-dirlinks`; the root was entered with chdir().
    #[cfg(unix)]
    pub(super) fn delete_dir_device(&self, destination: &Path) -> Option<u64> {
        let follow = self.keep_dirlinks_enabled() || destination == self.destination_root();
        let metadata = if follow {
            fs::metadata(destination)
        } else {
            fs::symlink_metadata(destination)
        }
        .ok()?;
        if !metadata.is_dir() {
            return None;
        }
        crate::local_copy::overrides::device_identifier(destination, &metadata)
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
