impl CopyContext<'_> {
    /// Records one `--list-only` row for a source entry.
    ///
    /// upstream: generator.c:2016-2021 recv_generator() - under `list_only` the
    /// generator prints the entry with `list_file_entry()` and returns before
    /// any destination lookup, and main.c:754 `get_local_name()` returns NULL,
    /// so no destination state may shape the listing. `action` names the
    /// entry's kind; the record carries no creation flag, keeping the
    /// `--stats` created counts at zero.
    pub(super) fn record_listed_entry(
        &mut self,
        path: PathBuf,
        action: LocalCopyAction,
        metadata: &fs::Metadata,
        symlink_target: Option<PathBuf>,
    ) {
        let snapshot = LocalCopyMetadata::from_metadata(metadata, symlink_target);
        self.record(LocalCopyRecord::new(
            path,
            action,
            0,
            Some(snapshot.len()),
            Duration::default(),
            Some(snapshot),
        ));
    }

    /// Records a skip event for a non-regular file (e.g. socket, unknown type).
    ///
    /// Emits an `--info=NONREG` notice mirroring upstream rsync 3.5.1
    /// (generator.c:2554) under `INFO_GTE(NONREG, 1)`. NONREG is part of
    /// `info_verbosity[0]` (options.c:281), so the flag is enabled by
    /// default and fires regardless of `-v`. The wording matches upstream
    /// byte-for-byte: `skipping non-regular file "%s"`.
    pub(super) fn record_skipped_non_regular(&mut self, relative: Option<&Path>) {
        if let Some(path) = relative {
            self.note_skipped_non_regular(path);
            self.record(LocalCopyRecord::new(
                path.to_path_buf(),
                LocalCopyAction::SkippedNonRegular,
                0,
                None,
                Duration::default(),
                None,
            ));
        }
    }

    /// Emits the NONREG notice alone, without recording a transfer entry.
    ///
    /// This is the single owner of the message text and of its `INFO_GTE`
    /// gate. Callers that build their own `SkippedNonRegular` record - the
    /// symlink path needs one carrying a link-target snapshot - must call
    /// this, or the entry is reported only through the verbose renderer and
    /// therefore vanishes at default verbosity, where upstream still prints.
    pub(super) fn note_skipped_non_regular(&mut self, relative: &Path) {
        // Build the notice as raw bytes so a non-UTF-8 filename survives to the
        // render boundary and is escaped there, rather than being replaced with
        // U+FFFD by `format!()`'s `Display`. This mirrors upstream, whose
        // buffer is `skipping non-regular file "%s"` with the raw filename bytes
        // (generator.c:2557 `rprintf(FINFO, ...)`), escaped once in
        // `filtered_fwrite` (log.c:490). A control byte in the name is escaped
        // at the sink too, closing the CWE-117 terminal-injection facet.
        let mut message = b"skipping non-regular file \"".to_vec();
        message.extend_from_slice(&path_display_bytes(relative));
        message.push(b'"');
        info_log_bytes!(Nonreg, 1, message);
    }

    /// Records a skip event for a symbolic link whose creation the platform
    /// refuses without privilege - a Windows file symlink created by an
    /// unprivileged user without Developer Mode. Emits a warning, records the
    /// skip, and sets the soft-error flag so the transfer still finishes but
    /// exits `RERR_PARTIAL` (23), mirroring upstream's `FERROR_XFER` handling of
    /// a failed `do_symlink()`.
    ///
    /// Only reachable on Windows, where `create_symlink` can hit
    /// `ERROR_PRIVILEGE_NOT_HELD` on a file link with no junction fallback.
    #[cfg(windows)]
    pub(super) fn record_skipped_unsupported_symlink(
        &mut self,
        relative: Option<&Path>,
        target: &Path,
    ) {
        if let Some(path) = relative {
            info_log!(
                Nonreg,
                1,
                "skipping symlink \"{}\" -> \"{}\" (symlink creation requires Administrator or Developer Mode)",
                path.display(),
                target.display()
            );
            self.record(LocalCopyRecord::new(
                path.to_path_buf(),
                LocalCopyAction::SkippedNonRegular,
                0,
                None,
                Duration::default(),
                None,
            ));
        }
        self.unsupported_operation_skipped = true;
        self.walk_io_error = true;
    }

    /// Records a skip event for a directory (when `-r` is not enabled).
    ///
    /// Emits the notice here, not from the verbose renderer. Upstream's guard
    /// is `S_ISDIR(st.st_mode) && !xfer_dirs` and nothing else - there is no
    /// `INFO_GTE` and no verbosity test at either call site - so the line
    /// prints at DEFAULT verbosity. The event log this record joins is only
    /// collected when `verbosity > 0 || progress || list_only`, so a renderer
    /// arm alone is unreachable in exactly the case upstream prints. `--quiet`
    /// still suppresses it, at `rwrite()`'s FINFO arm, which
    /// `logging::message_stream` owns.
    /// upstream: flist.c:1772 and flist.c:3062 -
    /// `rprintf(FINFO, "skipping directory %s\n", ...)`: the bare relative name
    /// with no surrounding quotes and no trailing "(no recursion)" suffix.
    pub(super) fn record_skipped_directory(&mut self, relative: Option<&Path>) {
        if let Some(path) = relative {
            info_log!(Misc, 0, "skipping directory {}", path.display());
            self.record(LocalCopyRecord::new(
                path.to_path_buf(),
                LocalCopyAction::SkippedDirectory,
                0,
                None,
                Duration::default(),
                None,
            ));
        }
    }

    /// Records a skip event for a mount-point boundary (`--one-file-system`).
    pub(super) fn record_skipped_mount_point(&mut self, relative: Option<&Path>) {
        if let Some(path) = relative {
            self.record(LocalCopyRecord::new(
                path.to_path_buf(),
                LocalCopyAction::SkippedMountPoint,
                0,
                None,
                Duration::default(),
                None,
            ));
        }
    }

    /// Records a skip event for a symlink rejected by `--safe-links`.
    pub(super) fn record_skipped_unsafe_symlink(
        &mut self,
        relative: Option<&Path>,
        metadata: &fs::Metadata,
        target: PathBuf,
    ) {
        if let Some(path) = relative {
            let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, Some(target));
            self.record(LocalCopyRecord::new(
                path.to_path_buf(),
                LocalCopyAction::SkippedUnsafeSymlink,
                0,
                None,
                Duration::default(),
                Some(metadata_snapshot),
            ));
        }
    }

    /// Records the elapsed time spent generating the file list.
    pub(super) const fn record_file_list_generation(&mut self, elapsed: Duration) {
        if !elapsed.is_zero() {
            self.summary.record_file_list_generation(elapsed);
        }
    }

    /// Records a file list entry and accumulates its wire-encoded size.
    pub(super) fn record_file_list_entry(&mut self, relative: Option<&Path>) {
        if let Some(path) = relative {
            let size = encoded_path_len(path);
            self.summary.record_file_list_entry(size);
        }
    }

    /// Marks `relative` as an implied parent directory surfaced during this
    /// transfer and reports whether it is the first sighting. Returns `true`
    /// when the caller should emit the directory's flist entry (itemize row,
    /// `--stats` counters, verbose line), `false` when an earlier source arg
    /// already surfaced the same ancestor.
    ///
    /// upstream: flist.c:2532 `send_implied_dirs()` dedups shared ancestors via
    /// its `lastpath` cache and the later `flist_sort_and_clean()` pass so each
    /// implied directory appears once even when several `--relative` operands
    /// share a prefix. The local-copy executor never builds a shared sorted
    /// flist, so this set enforces the same one-entry-per-ancestor guarantee.
    pub(super) fn mark_implied_dir_emitted(&mut self, relative: &Path) -> bool {
        self.emitted_implied_dirs.insert(relative.to_path_buf())
    }

    /// Sets whether the records logged from here on belong to an absolute
    /// `--relative` operand, whose names the sender prints with a leading `/`.
    pub(super) const fn set_sender_names_rooted(&mut self, rooted: bool) {
        self.sender_names_rooted = rooted;
    }

    /// Reports whether the `--relative` operand whose source is `source_path` is
    /// wholly covered by an earlier operand whose subtree was already walked
    /// recursively. `true` means every flist entry this operand would emit (its
    /// implied parents, itself, and its recursive contents) is a duplicate of an
    /// entry an earlier operand already produced, so the caller must skip it
    /// entirely.
    ///
    /// The key is the operand's SOURCE filesystem path, not its
    /// destination-relative root: two `--relative` operands can map to the same
    /// relative subtree from different sources (e.g. `-R down/3/deep
    /// extra/./down/3/deep/extra.added.value`), and only the one physically
    /// living inside an already-walked source directory is redundant. Matching
    /// on the source path reproduces upstream's `flist_sort_and_clean()`
    /// (flist.c:3697-3727) collapse - which drops an entry only when an earlier
    /// operand already contributed that exact file/subtree - without wrongly
    /// dropping a distinct source that merely shares the relative suffix.
    pub(super) fn source_root_already_covered(&self, source_path: &Path) -> bool {
        self.expanded_source_roots
            .iter()
            .any(|root| source_root_covers(root, source_path))
    }

    /// Records the names, below the destination root, of the operands listed
    /// under `--delete-missing-args`. Must be called before the first deletion.
    pub(super) fn set_missing_operands(&mut self, names: HashSet<PathBuf>) {
        self.missing_operands = names;
    }

    /// Whether `name`, below the destination root, is a missing operand that
    /// `--delete-missing-args` deletes on its own visit.
    ///
    /// upstream: flist.c:3044-3048 lists it as a mode-0 entry.
    pub(super) fn is_missing_operand(&self, name: &Path) -> bool {
        self.missing_operands.contains(name)
    }

    /// Records `source_path` as a covering root: the source of a `--relative`
    /// directory operand whose whole subtree was just walked recursively. A
    /// subsequent operand whose source equals or descends from it is redundant
    /// (see [`Self::source_root_already_covered`]).
    pub(super) fn register_expanded_source_root(&mut self, source_path: PathBuf) {
        self.expanded_source_roots.push(source_path);
    }

    /// Consumes the context and returns the final [`CopyOutcome`].
    pub(super) fn into_outcome(mut self) -> CopyOutcome {
        self.summary.finalize_file_list_generation();
        CopyOutcome {
            summary: self.summary,
            events: self.events,
            destination_root: self.destination_root,
        }
    }

    /// Queues a directory for deferred deletion (processed after the transfer).
    /// When a deferred deletion for the same `destination` already exists, the
    /// new keep list is unioned into the existing entry so a sibling source's
    /// flist contributions cannot be unlinked by an earlier source's sweep.
    /// Mirrors upstream's shared-flist semantics where every source's entries
    /// are visible to every `delete_in_dir()` call.
    pub(super) fn defer_deletion(
        &mut self,
        destination: PathBuf,
        relative: Option<PathBuf>,
        keep: Vec<OsString>,
    ) {
        if let Some(existing) = self
            .deferred_ops
            .deletions
            .iter_mut()
            .find(|entry| entry.destination == destination)
        {
            for name in keep {
                if !existing
                    .keep
                    .iter()
                    .any(|existing_name| existing_name == &name)
                {
                    existing.keep.push(name);
                }
            }
            return;
        }
        self.deferred_ops.deletions.push(DeferredDeletion {
            destination,
            relative,
            keep,
            decided: None,
        });
    }

    /// Queues a `--delete-delay` deletion whose plan was already decided during
    /// the transfer walk (while the destination per-dir merge files were still
    /// absent). The flush executes `plan` verbatim, without re-scanning the
    /// destination or re-evaluating filters.
    ///
    /// upstream: generator.c:412 `remember_delete()` records the concrete
    /// victim during `delete_in_dir`; `do_delayed_deletions()` (generator.c:3449-3450)
    /// later unlinks it without any further filter check.
    pub(super) fn defer_decided_deletion(
        &mut self,
        destination: PathBuf,
        relative: Option<PathBuf>,
        plan: crate::delete::DeletePlan,
    ) {
        self.deferred_ops.deletions.push(DeferredDeletion {
            destination,
            relative,
            keep: Vec::new(),
            decided: Some(plan),
        });
    }

    /// Adds `keep_name` to the keep list of every queued deferred deletion
    /// whose `destination` is an ancestor of `child_path`. Allows a sibling
    /// source's file to protect itself from a previously-queued sweep on the
    /// same parent directory, replaying the shared-flist invariant upstream
    /// `delete_in_dir()` relies on.
    pub(super) fn register_keep_under_deferred_destination(&mut self, child_path: &Path) {
        let Some(parent) = child_path.parent() else {
            return;
        };
        let Some(name) = child_path.file_name() else {
            return;
        };
        let owned_name: OsString = name.to_os_string();
        for entry in &mut self.deferred_ops.deletions {
            if entry.destination.as_path() == parent
                && !entry.keep.iter().any(|existing| existing == &owned_name)
            {
                entry.keep.push(owned_name.clone());
            }
        }
    }

    /// Restores each transferred directory's real mode and source mtime after
    /// all late in-directory mutations complete - the single final directory
    /// touch-up pass, run once from the executor finalize after the
    /// delayed-update, deletion, and sync flushes.
    ///
    /// Two repairs happen here, both undoing side effects of keeping the
    /// directory usable during the transfer:
    ///
    /// - **Permissions.** A directory whose real mode lacks owner write was
    ///   kept temporarily writable during the traversal (see
    ///   `apply_final_directory_metadata`) so the deferred deletions/updates
    ///   could still write into it. The real, restricted mode is reinstated
    ///   here - LAST, after those mutations ran - matching upstream, where a
    ///   `--delete-after` / `--delay-updates` copy into a `0555` directory that
    ///   needs a child deletion/update would otherwise fail `EACCES`.
    /// - **Mtimes.** The delayed-update rename sweep, deferred deletions, and
    ///   backup file creation each bump the mtime of the directory they act in,
    ///   clobbering the value `apply_final_directory_metadata` set during the
    ///   traversal. Each directory's mtime is re-set from the source here.
    ///
    /// Directories are re-touched deepest-first so a child's perm/mtime change
    /// cannot re-clobber a parent processed earlier, matching the receiver's
    /// reverse iteration.
    ///
    /// The mtime repair is gated on `need_retouch_dir_times` (times preserved,
    /// `--omit-dir-times` off) and skipped when `--backup` is active without a
    /// backup directory, because backup file creation legitimately changes the
    /// destination directory mtimes. The perm repair is independent of that
    /// gating and always runs for the directories that were kept writable.
    ///
    /// upstream: generator.c:3473-3475 - touch_up_dirs(dir_flist, -1) runs
    /// after handle_delayed_updates() and the delete phase; generator.c:3055
    /// touch_up_dirs(); generator.c:3084 fix_dir_perms restores the real
    /// mode; generator.c:3279 need_retouch_dir_times = preserve_mtimes &&
    /// !omit_dir_times.
    ///
    /// # Errors
    ///
    /// Stops before the next directory once a shutdown signal has arrived.
    pub(super) fn touch_up_dirs(&mut self) -> Result<(), LocalCopyError> {
        let mut dirs = std::mem::take(&mut self.deferred_ops.finalized_dirs);
        let metadata_options = self.metadata_options();
        let preserve_times = metadata_options.times() && !self.omit_dir_times_enabled();
        // upstream: generator.c - skip retouching mtimes when make_backups &&
        // !backup_dir, since in-place backup file creation changes directory
        // mtimes on purpose. The perm restore is unaffected by backups.
        let backup_without_dir =
            self.options.backup_enabled() && self.options.backup_directory().is_none();
        let do_times = preserve_times && !backup_without_dir;

        // Deepest-first, so a child's perm/mtime change cannot re-clobber a
        // parent handled earlier. Deviation from upstream: generator.c:3071
        // touch_up_dirs() walks the list forward (`for (i = start; i <= end; ...)`).
        dirs.sort_by(|a, b| {
            b.path
                .components()
                .count()
                .cmp(&a.path.components().count())
        });
        for dir in dirs {
            self.check_shutdown()?;
            // Reinstate the real (restricted) directory mode last, after every
            // deferred deletion/update ran while the directory was kept
            // writable. This runs regardless of the mtime gating above.
            // upstream: generator.c:3088-3089 - fix_dir_perms does
            // do_chmod_at(fname, file->mode) before the mtime repair.
            #[cfg(unix)]
            if let Some(mode) = dir.restore_mode {
                let _ = self.set_directory_mode(&dir.path, mode);
            }

            if !do_times {
                continue;
            }
            let Some(mtime) = dir.mtime else {
                continue;
            };
            // upstream: generator.c:3092 - only re-set when mtime_differs(), so
            // directories untouched by a late mutation are left alone. Neither
            // call follows a symlink that --keep-dirlinks kept there.
            let needs_update = destination_directory_metadata(self.entered_root(), &dir.path)
                .is_ok_and(|meta| meta.modified_filetime() != mtime);
            if needs_update {
                let _ = ::metadata::set_directory_mtime(&dir.path, mtime, &metadata_options);
            }
        }
        Ok(())
    }

    /// Changes the mode of a directory that may have been replaced since it was
    /// seen. The name is resolved as for every other attribute of the entry, so a
    /// symlink in its place is refused, with `--keep-dirlinks` too.
    ///
    /// upstream: generator.c `gen_entry_chmod()`, syscall.c
    /// `do_fchmodat_nofollow()`
    #[cfg(unix)]
    pub(super) fn set_directory_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        ::metadata::set_transfer_directory_mode(path, mode, &self.metadata_options())
            .map_err(|error| error.into_parts().2)
    }

    /// Executes all queued deferred deletions, unless I/O errors suppress them.
    ///
    /// Deletions modify the parent directory's mtime. When `-t` is active the
    /// directory mtime was already set by `apply_final_directory_metadata`.
    /// Capture each directory's mtime before deletion and restore it afterwards
    /// to match upstream rsync's behaviour where the receiver sets directory
    /// times independently of the generator's delayed-deletion phase.
    ///
    /// This per-operation restore is now redundant with the final
    /// [`touch_up_dirs`](Self::touch_up_dirs) pass (both re-apply the same
    /// source mtime). It is intentionally retained here to keep this change
    /// scoped to one concern; folding it into the final pass is a deferred DRY
    /// cleanup. Both set the identical value, so the overlap is harmless.
    /// upstream: generator.c:3449-3450 do_delayed_deletions() runs after generate_files()
    pub(super) fn flush_deferred_deletions(&mut self) -> Result<(), LocalCopyError> {
        // Nothing queued means no delete pass ran, so there is no notice to
        // emit - upstream only prints the skip notice from inside delete_in_dir
        // when a deletion was actually pending. Checking this first avoids a
        // spurious "IO error encountered -- skipping file deletion" when an
        // I/O error occurred (e.g. an unconvertible --iconv name) but --delete
        // was not requested.
        if self.deferred_ops.deletions.is_empty() {
            return Ok(());
        }
        // No I/O-error gate here, deliberately. Upstream has exactly ONE
        // `io_error & IOERR_GENERAL && !ignore_errors` test, inside
        // `delete_in_dir()` (generator.c:346) - the site that DECIDES what to
        // delete. `do_delayed_deletions()` (generator.c:317-339) is a pure
        // executor: it replays the recorded plan through `delete_item()` with
        // no gate at all. `--delete-delay` keeps `allow_inc_recurse` set
        // (compat.c:179-182 clears it for delete_before/delete_after/
        // delay_updates/prune_empty_dirs, not for delete_during == 2), so the
        // decision is made while walking the root, before a later directory's
        // scan error has been seen - and upstream deletes.
        //
        // Re-testing the gate at flush time asked the question at a moment
        // upstream never asks it, and answered it against a value that had
        // moved. oc's decision-time gate lives at
        // `decide_and_defer_delayed_deletions`, which is the analogue of
        // `delete_in_dir` and is where the check belongs.
        let metadata_options = self.metadata_options();
        let preserve_times = metadata_options.times() && !self.omit_dir_times_enabled();
        let mut pending = std::mem::take(&mut self.deferred_ops.deletions);
        // The --delete-after pass is the one place a send-time error does
        // gate deletion: it rescans once the transfer is over. A
        // --delete-delay plan and the multi-source downgrade were gated when
        // they were decided.
        // upstream: generator.c do_delete_pass() runs delete_in_dir() after
        // the transfer, when io_error holds the sender's MSG_IO_ERROR
        // (sender.c:909-910).
        if self.options.delete_timing() == Some(crate::local_copy::DeleteTiming::After)
            && pending.iter().any(|entry| entry.decided.is_none())
            && self.after_pass_blocked_by_io_error()
        {
            pending.retain(|entry| entry.decided.is_some());
        }
        // Deferred entries are queued in post-order (a directory defers its own
        // sweep AFTER recursing into and deferring its children). Upstream's
        // `do_delete_pass` instead walks the flist forward - parent before child
        // (generator.c:435-456). Restore that pre-order so the persistent
        // destination delete-filter chain loads each parent's `.rsync-filter`
        // rules BEFORE a subdirectory's sweep, letting them inherit down the
        // destination tree (exclude.c:900). A path-ascending sort places every
        // ancestor directory before its descendants.
        pending.sort_by(|a, b| a.destination.cmp(&b.destination));
        let pending = self.order_delete_pass(pending)?;
        for entry in pending {
            self.enforce_timeout()?;
            // Capture directory mtime before deletion modifies it.
            let saved_times = if preserve_times {
                destination_directory_metadata(self.entered_root(), &entry.destination)
                    .ok()
                    .map(|m| m.modified_filetime())
            } else {
                None
            };
            let relative = entry.relative.as_deref();
            match entry.decided {
                // --delete-delay: execute the plan decided during the walk.
                Some(plan) => crate::local_copy::executor::execute_decided_deletion(
                    self,
                    entry.destination.as_path(),
                    relative,
                    plan,
                )?,
                // --delete-after / multi-source downgrade: decide (rescan +
                // filter) and delete now that the destination merge files are
                // present. The persistent delete-filter chain (advanced inside
                // build_plan_for_directory) inherits each parent's rules into
                // its subdirectories because `pending` was sorted parent-first.
                None => delete_extraneous_entries(
                    self,
                    entry.destination.as_path(),
                    relative,
                    &entry.keep,
                )?,
            }
            // Restore directory mtime that deletion invalidated.
            if let Some(mtime) = saved_times {
                let _ =
                    ::metadata::set_directory_mtime(&entry.destination, mtime, &metadata_options);
            }
        }
        Ok(())
    }

    /// Tracks a newly created filesystem entry for rollback on timeout.
    pub(super) fn register_created_path(
        &mut self,
        path: &Path,
        kind: CreatedEntryKind,
        existed_before: bool,
    ) {
        if self.mode.is_dry_run() || existed_before {
            return;
        }
        self.deferred_ops.created_entries.push(CreatedEntry {
            path: path.to_path_buf(),
            kind,
        });
    }

    /// Returns the path of the most recently created entry, if any.
    pub(crate) fn last_created_entry_path(&self) -> Option<&Path> {
        self.deferred_ops
            .created_entries
            .last()
            .map(|entry| entry.path.as_path())
    }

    /// Removes the most recently created entry from the rollback tracker.
    pub(crate) fn pop_last_created_entry(&mut self) {
        self.deferred_ops.created_entries.pop();
    }

    /// Rolls back created entries if the error is a timeout.
    pub(super) fn rollback_on_error(&mut self, error: &LocalCopyError) {
        if matches!(error.kind(), LocalCopyErrorKind::Timeout { .. }) {
            self.rollback_created_entries();
        }
    }

    /// Removes all entries created during the transfer (files, dirs, symlinks,
    /// etc.) in reverse order.
    pub(super) fn rollback_created_entries(&mut self) {
        while let Some(entry) = self.deferred_ops.created_entries.pop() {
            match entry.kind {
                CreatedEntryKind::Directory => {
                    let _ = fs::remove_dir(&entry.path);
                }
                CreatedEntryKind::File
                | CreatedEntryKind::Symlink
                | CreatedEntryKind::Fifo
                | CreatedEntryKind::Device
                | CreatedEntryKind::HardLink => {
                    let _ = fs::remove_file(&entry.path);
                }
            }
        }
    }
}

/// Returns `true` when the covering source directory `root` contains (or is)
/// the source path `candidate`. Uses component-wise [`Path::starts_with`], so a
/// covering root `a/b` matches `a/b` and `a/b/c` but NOT the sibling `a/bc` -
/// only whole path components count, never a raw byte prefix. Both arguments are
/// source filesystem paths, so a descendant match means `candidate`'s bytes were
/// physically walked when `root`'s subtree was expanded.
///
/// upstream: flist.c:3697-3727 flist_sort_and_clean() collapses an operand that
/// duplicates a subtree already contributed by an earlier `--relative` operand.
fn source_root_covers(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

/// Returns the wire-encoded byte length of a path (platform-aware, with null
/// terminator).
fn encoded_path_len(path: &Path) -> usize {
    const NULL_TERMINATOR: usize = 1;

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        path.as_os_str().as_bytes().len() + NULL_TERMINATOR
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        path.as_os_str().encode_wide().count() * 2 + NULL_TERMINATOR
    }

    #[cfg(not(any(unix, windows)))]
    {
        path.to_string_lossy().len() + NULL_TERMINATOR
    }
}

#[cfg(test)]
mod source_root_covers_tests {
    use super::source_root_covers;
    use std::path::Path;

    /// A covering source directory must match itself and any source physically
    /// beneath it - these are the redundant operands upstream collapses in
    /// flist_sort_and_clean().
    #[test]
    fn covers_self_and_descendants() {
        let root = Path::new("a/b");
        assert!(source_root_covers(root, Path::new("a/b")), "equal root");
        assert!(source_root_covers(root, Path::new("a/b/c")), "child dir");
        assert!(
            source_root_covers(root, Path::new("a/b/c/f2")),
            "deep descendant"
        );
    }

    /// The key is the SOURCE path, not the destination-relative root. Two
    /// operands can map to the same relative subtree from different sources - e.g.
    /// upstream's relative.test runs `-R down/3/deep extra/./down/3/deep/extra.added.value`,
    /// where the second source lives under `extra/` and is NOT inside the first
    /// operand's walked directory. It must not be treated as covered, or the
    /// distinct file is silently dropped (flist_sort_and_clean keeps it because
    /// no earlier entry produced it).
    #[test]
    fn does_not_cover_distinct_source_with_shared_relative_suffix() {
        let walked = Path::new("down/3/deep");
        let other_source = Path::new("extra/down/3/deep/extra.added.value");
        assert!(
            !source_root_covers(walked, other_source),
            "distinct source under extra/ must remain transferable"
        );
    }

    /// A sibling that merely shares a byte prefix (`a/bc` vs `a/b`) is NOT
    /// covered: it contributes its own distinct subtree, so deduping it would
    /// wrongly drop real entries. Component-wise matching guards this.
    #[test]
    fn does_not_cover_byte_prefix_siblings() {
        let root = Path::new("a/b");
        assert!(!source_root_covers(root, Path::new("a/bc")));
        assert!(!source_root_covers(root, Path::new("a/bcd/e")));
        assert!(
            !source_root_covers(root, Path::new("a")),
            "ancestor is not covered"
        );
        assert!(!source_root_covers(root, Path::new("x/y")), "unrelated");
    }
}
