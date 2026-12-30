// `--delay-updates` staging: recording deferred updates during the walk and
// committing them after it. upstream: receiver.c's delayed-update list.
impl CopyContext<'_> {
    /// Records a finalized directory for the final
    /// [`touch_up_dirs`](Self::touch_up_dirs) pass.
    ///
    /// Called by `apply_final_directory_metadata` during the traversal. Late
    /// in-directory mutations (the delayed-update rename sweep, deferred
    /// deletions, backup file creation) bump the directory mtime and require the
    /// directory to stay writable, so the final pass re-applies the recorded
    /// source mtime and reinstates the restricted mode last.
    ///
    /// `mtime` is the source mtime to re-apply (when times are preserved) and
    /// `restore_mode` is the restricted mode to reinstate for a directory that
    /// was kept writable during the transfer.
    pub(super) fn record_finalized_directory(
        &mut self,
        destination: &Path,
        mtime: Option<filetime::FileTime>,
        restore_mode: Option<u32>,
    ) {
        self.deferred_ops.finalized_dirs.push(FinalizedDir {
            path: destination.to_path_buf(),
            mtime,
            restore_mode,
        });
    }

    /// Queues a deferred update for `--delay-updates` and records the hard-link
    /// source. The staging directory is tracked for cleanup after commit.
    pub(super) fn register_deferred_update(&mut self, update: DeferredUpdate) {
        // Track the staging directory for rmdir once every update has been moved
        // out of it. The guard reports it only for a RELATIVE `--partial-dir`;
        // an absolute one is a reserved location upstream never removes.
        //
        // upstream: receiver.c:779 handle_partial_dir(partialptr, PDIR_DELETE)
        // after the delayed rename succeeds.
        if let Some(dir) = update.guard.partial_dir_to_remove() {
            self.deferred_ops
                .delay_staging_dirs
                .insert(dir.to_path_buf());
        }
        let metadata = update.metadata.clone();
        let destination = update.destination.clone();
        let source = &update.path_context.source;
        self.record_hard_link_for_path(source, &metadata, &destination);
        if self
            .existing_hard_link_target_for_path(source, &metadata)
            .is_some()
        {
            self.deferred_ops
                .delayed_leaders
                .insert(destination, DelayedLeader::Staged);
        }
        self.deferred_ops.updates.push(update);
    }

    /// What keeps the first name of the hard-linked file `source` from holding its
    /// new data, or `None` when nothing does.
    pub(super) fn delayed_leader(
        &self,
        source: &Path,
        metadata: &fs::Metadata,
    ) -> Option<DelayedLeader> {
        if self.deferred_ops.delayed_leaders.is_empty() {
            return None;
        }
        let leader = self.existing_hard_link_target_for_path(source, metadata)?;
        self.deferred_ops.delayed_leaders.get(&leader).copied()
    }

    /// Queues a later name of a hard-linked file until the first one is renamed.
    /// The entry at `destination` stays as it is until then.
    pub(super) fn defer_hard_link(
        &mut self,
        source: &Path,
        destination: &Path,
        metadata: &fs::Metadata,
        record_path: &Path,
        relative: Option<&Path>,
        file_size: u64,
    ) {
        let link = DeferredHardLink {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            metadata: metadata.clone(),
            record_path: record_path.to_path_buf(),
            relative: relative.map(Path::to_path_buf),
            file_size,
            source_attrs: self.take_entry_attrs(),
            operand: self.operand_state(),
        };
        self.deferred_ops.hard_links.push(link);
    }

    /// Commits a single deferred update matching the given destination path,
    /// if one exists in the queue.
    pub(super) fn commit_deferred_update_for(
        &mut self,
        destination: &Path,
    ) -> Result<(), LocalCopyError> {
        if let Some(index) = self
            .deferred_ops
            .updates
            .iter()
            .position(|update| update.destination.as_path() == destination)
        {
            let update = self.deferred_ops.updates.swap_remove(index);
            self.finalize_deferred_update(update)?;
        }
        Ok(())
    }

    /// Creates all symlinks deferred by `--delay-symlinks`.
    pub(super) fn flush_deferred_symlinks(&mut self) -> Result<(), LocalCopyError> {
        let symlinks = std::mem::take(&mut self.deferred_ops.symlinks);
        for s in symlinks {
            crate::local_copy::executor::copy_symlink_immediate(
                self,
                &s.source,
                &s.destination,
                &s.metadata,
                &s.metadata_options,
                s.relative.as_deref(),
            )?;
        }
        Ok(())
    }

    /// Renames all remaining deferred updates, then links the names that waited
    /// for them, and removes empty staging directories.
    ///
    /// One failed file does not keep the others from being finished. The first
    /// such error is returned.
    ///
    /// upstream: receiver.c:746 handle_delayed_updates(), hlink.c:510
    /// finish_hard_link()
    pub(super) fn flush_deferred_updates(
        &mut self,
    ) -> Result<Option<LocalCopyError>, LocalCopyError> {
        let mut first_error = None;
        // A name that cannot be linked is copied and staged like any other file,
        // and the rest of its group waits for that rename.
        while !self.deferred_ops.updates.is_empty() || !self.deferred_ops.hard_links.is_empty() {
            for update in std::mem::take(&mut self.deferred_ops.updates) {
                // A stop leaves the remaining updates in the staging directory:
                // their guards keep a completed file where it was staged.
                self.check_shutdown()?;
                let result = self.finalize_deferred_update(update);
                self.settle_late_entry(result, &mut first_error)?;
            }
            for link in std::mem::take(&mut self.deferred_ops.hard_links) {
                self.check_shutdown()?;
                let result = self.finish_deferred_hard_link(link);
                self.settle_late_entry(result, &mut first_error)?;
            }
        }
        self.check_shutdown()?;

        // Remove empty `.~tmp~` staging directories after all deferred files
        // have been moved to their final locations. This covers both updates
        // committed here and those committed early via `commit_deferred_update_for`.
        //
        // upstream: receiver.c -- handle_partial_dir(partialptr, PDIR_DELETE)
        let dirs = std::mem::take(&mut self.deferred_ops.delay_staging_dirs);
        for dir in &dirs {
            let _ = fs::remove_dir(dir);
        }

        Ok(first_error)
    }

    /// Reports the failure of one entry finished after the walk, as the walk
    /// does for its entries. Returns only an error that ends the run.
    fn settle_late_entry(
        &mut self,
        result: Result<(), LocalCopyError>,
        first_error: &mut Option<LocalCopyError>,
    ) -> Result<(), LocalCopyError> {
        match result.map_err(|error| error.report_commit_failure(&self.destination_root)) {
            Err(error) if error.is_io_error() => {
                if !error.is_vanished_error() {
                    self.record_transfer_io_error();
                }
                first_error.get_or_insert(error);
                Ok(())
            }
            result => result,
        }
    }

    /// Prints upstream's line for a staged file that was not renamed onto
    /// `destination`. Any other error is returned unchanged.
    ///
    /// upstream: receiver.c:770-772 handle_delayed_updates()
    fn report_delayed_rename_failure(
        &self,
        destination: &Path,
        error: LocalCopyError,
    ) -> LocalCopyError {
        use crate::commit_failure::{CommitOp, commit_op_failure};

        let LocalCopyErrorKind::Io { source, .. } = error.kind() else {
            return error;
        };
        let Some((CommitOp::Rename, staged)) = commit_op_failure(source) else {
            return error;
        };
        let staged = staged.strip_prefix(&self.destination_root).unwrap_or(staged);
        logging::escape::eprint_terminal_fmt(format_args!(
            "rsync: [receiver] rename failed for {} (from {}): {}",
            logging::full_fname(destination),
            staged.display(),
            crate::local_copy::upstream_io_error(source),
        ));
        error.reported()
    }

    /// Links one waiting name, or copies it when it cannot be linked. What
    /// stands at its destination is examined only now.
    fn finish_deferred_hard_link(&mut self, link: DeferredHardLink) -> Result<(), LocalCopyError> {
        self.restore_operand(link.operand)?;
        self.set_entry_attrs(link.source_attrs);
        let result = crate::local_copy::executor::place_file(
            self,
            &link.source,
            &link.destination,
            &link.metadata,
            &link.record_path,
            link.relative.as_deref(),
            link.file_size,
        );
        self.take_entry_attrs();
        result.map(|_kept| ())
    }

    /// Commits a single deferred update: moves the staged file to its final
    /// path and applies metadata.
    pub(super) fn finalize_deferred_update(
        &mut self,
        update: DeferredUpdate,
    ) -> Result<(), LocalCopyError> {
        let DeferredUpdate {
            guard,
            metadata,
            metadata_options,
            mode,
            path_context,
            destination,
            source_attrs,
            start_dir,
            #[cfg(all(unix, feature = "xattr"))]
            preserve_xattrs,
            #[cfg(all(any(unix, windows), feature = "acl"))]
            preserve_acls,
        } = update;

        #[cfg(not(any(all(unix, feature = "xattr"), all(any(unix, windows), feature = "acl"))))]
        let _ = &path_context.source;

        // Deferred updates have no open fd, so the cross-device flag is unused.
        let _cross_device = match guard.commit() {
            Ok(cross_device) => cross_device,
            Err(error) => {
                if let Some(leader) = self.deferred_ops.delayed_leaders.get_mut(&destination) {
                    *leader = DelayedLeader::NotRenamed;
                }
                return Err(self.report_delayed_rename_failure(&destination, error));
            }
        };
        self.deferred_ops.delayed_leaders.remove(&destination);

        self.apply_metadata_and_finalize(
            destination.as_path(),
            FinalizeMetadataParams {
                metadata: &metadata,
                metadata_options,
                mode,
                path_context: MetadataPathContext {
                    source: path_context.source.as_path(),
                    relative: path_context.relative.as_deref(),
                    file_type: path_context.file_type,
                    destination_previously_existed: path_context.destination_previously_existed,
                },
                // upstream: receiver.c:746 handle_delayed_updates() - deferred
                // updates have already committed the rename + applied dest_mode
                // at the original commit site, so there is no pre-transfer stat to recover
                // here.
                pre_transfer_meta: None,
                source_attrs: Some(source_attrs),
                start_dir: Some(start_dir),
                // An update that failed its check is written in place, so it
                // is never deferred.
                verify_failed: false,
                #[cfg(unix)]
                file: None, // No open file available for deferred updates
                #[cfg(all(unix, feature = "xattr"))]
                preserve_xattrs,
                #[cfg(all(any(unix, windows), feature = "acl"))]
                preserve_acls,
            },
        )
    }
}
