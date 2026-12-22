/// Directory entry a delete pass visits `relative` as, for `f_name_cmp` order.
#[cfg(unix)]
fn delete_order_key(relative: Option<&Path>) -> protocol::flist::FileEntry {
    let name = relative.unwrap_or_else(|| Path::new("."));
    protocol::flist::FileEntry::new_directory(name.to_path_buf(), 0o755)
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
        }
        let created = self.delete_dir_device(destination).is_none();
        self.delete_top_dirs
            .entry(destination.to_path_buf())
            .or_insert(created);
    }

    /// No device ids to compare: the delete pass is not bounded here.
    #[cfg(not(unix))]
    pub(super) fn note_delete_top_dir(&mut self, _destination: &Path) {}

    /// Applies the `--one-file-system` rule to the next directory of the delete
    /// pass and reports whether its entries may be listed. Without `-x` every
    /// directory is admitted.
    ///
    /// upstream: generator.c:351-361 `delete_in_dir()`.
    #[cfg(unix)]
    pub(super) fn enter_delete_dir(&mut self, destination: &Path) -> bool {
        if !self.one_file_system_enabled() {
            return true;
        }
        let Some(root) = self.delete_dir_device(self.destination_root()) else {
            return true;
        };
        let timing = self.options.delete_timing().unwrap_or(DeleteTiming::During);
        let top_dir = self.delete_top_dirs.get(destination).copied();
        let created = top_dir == Some(true);
        // upstream: generator.c:425 do_delete_pass() finds no such directory
        // before the transfer, and FLAG_MISSING_DIR skips it in a dry run.
        if created && (self.mode.is_dry_run() || matches!(timing, DeleteTiming::Before)) {
            return false;
        }
        // upstream: generator.c:1856-1872 - incremental recursion with
        // directory times to keep makes a directory on an earlier visit.
        let made_on_earlier_visit = self.inc_recurse_enabled()
            && self.metadata_options().times()
            && !self.omit_dir_times_enabled();
        let device = if created && !made_on_earlier_visit && !matches!(timing, DeleteTiming::After)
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
        let devices = self
            .delete_devices
            .get_or_insert_with(|| crate::delete::DeleteDevices::new(root));
        let device = device.unwrap_or_else(|| devices.current());
        let admitted = devices.admits(top_dir.is_some(), device);
        if !admitted {
            // Another operand may still name this directory itself.
            self.swept_directories.remove(destination);
        }
        admitted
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

    /// The device of a destination directory, or `None` if there is none.
    ///
    /// upstream: generator.c:425, :1782 - both stats follow a symlink only
    /// under `--keep-dirlinks`; the root was entered with chdir().
    #[cfg(unix)]
    fn delete_dir_device(&self, destination: &Path) -> Option<u64> {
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
