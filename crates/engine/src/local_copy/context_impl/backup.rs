// `--backup` / `--backup-dir` staging of an existing destination entry,
// and the forced removal that makes room for a replacement.
// upstream: backup.c `make_backup()`, `get_backup_name()`.
impl CopyContext<'_> {
    /// Reports whether `--safe-links` forbids backing up `destination`,
    /// emitting upstream's `SYMSAFE,1` notice when it does.
    ///
    /// upstream: `backup.c:820-841` gates the hard-link/rename fast path and
    /// `backup.c:911-918` gates the copy fallback on the same rule. Upstream
    /// carries both because `link_or_rename()` would otherwise hard-link an
    /// escaping symlink into the backup area and `goto success`, never reaching
    /// the copy path's check - its own comment at `backup.c:813-819` says so.
    /// Routing both oc sites through one predicate is what stops them drifting
    /// apart again, which is exactly how the fast path came to be unguarded.
    ///
    /// A `readlink` failure refuses the backup rather than permitting it:
    /// upstream fails closed at `backup.c:826-831` on the same reasoning, that
    /// an unverifiable target must not be preserved into the backup area.
    fn backup_refused_by_safe_links(
        &self,
        destination: &Path,
        file_type: fast_io::EntryFileType,
    ) -> bool {
        if !(file_type.is_symlink()
            && self.options.links_enabled()
            && self.options.safe_links_enabled())
        {
            return false;
        }

        let Ok(target) = fs::read_link(destination) else {
            // upstream: backup.c:827-828
            info_log!(
                Symsafe,
                1,
                "not backing up symlink with unreadable target \"{}\"",
                destination.display()
            );
            return true;
        };

        let safety_rel = destination
            .strip_prefix(self.destination_root())
            .unwrap_or(destination);
        if symlink_target_is_safe(&target, safety_rel) {
            return false;
        }

        // upstream: backup.c:834-837
        info_log!(
            Symsafe,
            1,
            "not backing up unsafe symlink \"{}\" -> \"{}\"",
            destination.display(),
            target.display()
        );
        true
    }

    /// Hard-links, renames, or copies an existing destination entry to the
    /// backup location when `--backup` is enabled.
    ///
    /// `prefer_rename` mirrors upstream's `make_backup(fname, prefer_rename)`
    /// parameter: callers backing up an item that is about to be unlinked
    /// outright (the delete pass) pass `true` to skip straight to the rename
    /// tier, since the caller removes the original right after regardless of
    /// which strategy placed the backup (`delete.c:323-343`). Callers backing
    /// up an item before overwriting it with fresh content pass `false` so
    /// the hard-link tier runs first (`rsync.c:957` `finish_transfer()`,
    /// `receiver.c:755` `handle_delayed_updates()`).
    ///
    /// `role` is upstream's `who_am_i()` at the call site - `receiver` for
    /// those two, `generator` for `delete.c:325` and `generator.c:2960` - and
    /// tags a refused step of the backup's `set_file_attrs()` (backup.c:963),
    /// which is reported without stopping the copy.
    ///
    /// Emits an `--info=BACKUP` notice mirroring upstream
    /// (backup.c:975-976) under `INFO_GTE(BACKUP, 1)` once the backup has been
    /// placed successfully. The wording matches upstream byte-for-byte:
    /// `backed up <fname> to <buf>`.
    ///
    /// `Ok` lets the caller remove or replace `destination`, so it means that
    /// the backup exists, that upstream makes none for this entry, or that
    /// `destination` itself is gone. "Not found" about the backup side is an
    /// error: another program can remove the backup directory at any time.
    ///
    /// upstream: rsync 3.5.3 backup.c `make_backup_inner()` returns 3 only when
    /// `x_lstat(fname)` fails; every later failure returns 0.
    pub(super) fn backup_existing_entry(
        &mut self,
        destination: &Path,
        _relative: Option<&Path>,
        file_type: impl Into<fast_io::EntryFileType>,
        prefer_rename: bool,
        role: &'static str,
    ) -> Result<(), LocalCopyError> {
        if !self.options.backup_enabled() || self.mode.is_dry_run() {
            return Ok(());
        }

        let file_type: fast_io::EntryFileType = file_type.into();
        if file_type.is_dir() {
            return Ok(());
        }

        // Always derive the relative path from destination/destination_root
        // rather than using the source-relative path. The source-relative path
        // may not include the source directory basename (e.g., "nested/file.txt"
        // instead of "source/nested/file.txt"), causing backup files to be
        // placed at the wrong location when --backup-dir is used.
        // upstream: backup.c:get_backup_name() uses the destination-relative path
        let backup_path = compute_backup_path(
            self.destination_root(),
            destination,
            None,
            self.options.backup_directory(),
            self.options.backup_suffix(),
        );
        let failed = |error| LocalCopyError::backup(destination, &backup_path, error);

        if let Some(parent) = backup_path.parent()
            && !parent.as_os_str().is_empty()
        {
            // upstream: backup.c:copy_valid_path() - create any new backup
            // subdirectories, mirroring the source dir attrs onto each and
            // clearing non-directory obstructions.
            create_backup_parents(
                self.destination_root(),
                self.options.backup_directory(),
                self.options.backup_suffix(),
                parent,
                &self.metadata_options(),
                &self.backup_dir_cache,
            )
            .map_err(failed)?;
        }

        // upstream: backup.c:820-841 - honour --safe-links BEFORE the
        // hard-link/rename fast path. Without this the fast path preserves an
        // escaping symlink in the backup area and returns successfully, so the
        // cross-device check further down is never consulted.
        if self.backup_refused_by_safe_links(destination, file_type) {
            return Ok(());
        }

        let clear_stale_backup = || {
            refuse_backup_over_directory(
                self.options.backup_directory(),
                self.options.backup_suffix(),
                &backup_path,
            )?;
            remove_stale_backup_entry(&backup_path)
        };

        // upstream: backup.c:770-777 link_or_rename() - try a hard link into
        // the backup area first when the caller doesn't prefer a rename
        // outright. A successful link leaves the destination's inode as the
        // backup, so no metadata reapply is needed below (same as RENAME).
        let hard_linked = if prefer_rename {
            None
        } else {
            match create_backup_hard_link(destination, &backup_path) {
                Ok(()) => Some(BackupStrategy::HardLink),
                Err(error) if is_vanished(&error, destination) => return Ok(()),
                // upstream: backup.c:857-870 - a stale backup entry is
                // removed and the hard link retried once.
                Err(error) if is_stale_backup_conflict(&error) => {
                    clear_stale_backup().map_err(failed)?;
                    match create_backup_hard_link(destination, &backup_path) {
                        Ok(()) => Some(BackupStrategy::HardLink),
                        Err(_) => None,
                    }
                }
                // Any other failure (e.g. EXDEV across a `--backup-dir` on a
                // different filesystem, or a type the platform cannot
                // hard-link) falls through to the rename tier below, mirroring
                // `link_or_rename`'s in-call rename fallback. Deviation from
                // upstream: backup.c:776 takes that fallback only for a regular
                // file; any other type goes straight to the copy tier.
                Err(_) => None,
            }
        };

        // Track which backup strategy succeeded so we can emit the matching
        // upstream `--debug=BACKUP` trace (HLINK, RENAME, COPY, SYMLINK, or
        // DEVICE).
        // upstream: backup.c:link_or_rename and the fall-through copy_file path.
        let strategy = if let Some(strategy) = hard_linked {
            strategy
        } else {
            match backup_rename(destination, &backup_path) {
                Ok(()) => BackupStrategy::Rename,
                Err(error) if is_vanished(&error, destination) => return Ok(()),
                // upstream: backup.c:857-870 - link_or_rename failing with EEXIST or
                // EISDIR is recoverable: lstat the target and call delete_item with
                // DEL_RECURSE, then retry. EISDIR fires when the backup-dir already
                // contains a directory at the path we need (e.g. user pre-created
                // it, or a previous backup left a tree there); without this arm,
                // backup test 4 from upstream backup.test fails as exit-23 fatal.
                // Windows reports renaming a file onto an existing directory as
                // ERROR_ACCESS_DENIED (PermissionDenied) rather than EEXIST/EISDIR,
                // so it must enter the same recovery arm; the inner symlink_metadata
                // re-stat below still gates removal on the target actually existing,
                // so a genuine permission error falls through to the retry-and-fail
                // path unchanged.
                Err(error) if is_stale_backup_conflict(&error) => {
                    clear_stale_backup().map_err(failed)?;
                    fs::rename(destination, &backup_path).map_err(failed)?;
                    BackupStrategy::Rename
                }
                Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                    // upstream: backup.c:911-918 - the copy fallback re-checks
                    // --safe-links before recreating the symlink. Upstream keeps
                    // this alongside the fast-path check above; both go through the
                    // one predicate so they cannot implement different rules.
                    if self.backup_refused_by_safe_links(destination, file_type) {
                        return Ok(());
                    }
                    match copy_entry_to_backup(
                        destination,
                        &backup_path,
                        file_type,
                        self.options.devices_enabled(),
                        self.options.specials_enabled(),
                        self.options.fake_super_enabled(),
                    )
                    .map_err(|error| match error.into_kind() {
                        LocalCopyErrorKind::Io { source, .. } => failed(source),
                        kind => kind.into(),
                    })? {
                        Some(strategy) => strategy,
                        // upstream: backup.c:929-940 - a non-regular file that is
                        // neither backed up as a device/special (gates off) nor a
                        // symlink is skipped; make_backup returns 3 and leaves no
                        // backup, so emit no trace and no "backed up" notice.
                        None => return Ok(()),
                    }
                }
                Err(error) => return Err(failed(error)),
            }
        };

        // upstream: backup.c:961-964 - set_file_attrs(buf, file, NULL, fname,
        // ATTRS_ACCURATE_TIME) copies the source node's mode/owner/times onto
        // the freshly-created backup node (with preserve_xattrs temporarily
        // cleared), overriding the umask/copy defaults. Every cross-device copy
        // fallback needs this - regular file (COPY), symlink (SYMLINK), and
        // device/special (DEVICE) - because fs::copy/create_symlink/mknod leave
        // the backup owned by the caller (root), whereas upstream reapplies the
        // source uid/gid/mode/mtime. The same-fs rename path carries the inode's
        // attributes verbatim and is skipped here.
        if matches!(
            strategy,
            BackupStrategy::Copy | BackupStrategy::Symlink | BackupStrategy::Device
        ) && let Ok(source_meta) = fs::symlink_metadata(destination)
        {
            let metadata_options = self.metadata_options();
            // upstream: rsync.c:set_file_attrs() skips chmod for symlinks and
            // applies ownership/times with AT_SYMLINK_NOFOLLOW.
            // upstream: backup.c:963 ignores set_file_attrs()' result - a
            // refused step is its own FERROR_XFER line and the backup stands.
            if strategy == BackupStrategy::Symlink {
                let applied = apply_symlink_metadata_with_options(
                    &backup_path,
                    &source_meta,
                    &metadata_options,
                );
                self.settle_set_file_attrs(role, applied)?;
            } else {
                let applied = ::metadata::apply_backup_metadata(
                    &backup_path,
                    &source_meta,
                    &metadata_options,
                );
                self.settle_set_file_attrs(role, applied)?;
                // upstream: backup.c:880-885 - the copy tier reads the
                // PRE-IMAGE's access ACL off the source leaf (`get_acl_fdat`)
                // and caches it against the backup's file_struct
                // (`cache_tmp_acl`) BEFORE `copy_file`; `set_file_attrs` at
                // backup.c:963 then stamps it onto the backup through
                // `set_acl_fdat` (rsync.c:828-829). The hard-link and rename tiers
                // `goto success` at backup.c:848 and never reach that block -
                // they move or share the inode, so the ACL travels with it for
                // free. Only the tiers that create a FRESH node need the
                // explicit carry, and `io::copy` in `copy_pre_image_to_backup`
                // moves bytes and mode bits alone.
                //
                // Upstream's own `!S_ISLNK(file->mode)` guard at backup.c:881
                // excludes the SYMLINK tier (a symlink holds no ACL, and
                // rsync.c:828 re-checks the same predicate), which is why this
                // sits in the non-symlink arm alongside COPY and DEVICE.
                //
                // `destination` is still the pre-image at this point: the copy
                // tier duplicates it and leaves the original for the caller's
                // rename to replace, so the ACL read below finds it.
                #[cfg(all(any(unix, windows), feature = "acl"))]
                // The backup copies the receiver's own file, so both halves
                // read it as the receiver does.
                sync_acls_if_requested(
                    self.options.acls_enabled(),
                    crate::local_copy::FakeSuperSides::both(self.options.fake_super_enabled()),
                    self.mode(),
                    destination,
                    &backup_path,
                    true,
                    None,
                )?;
            }
            // upstream: xattrs.c:set_stat_xattr() re-records the source stat in
            // `user.rsync.%stat` under --fake-super so the virtualised node's
            // mode/owner/rdev survive; no-op when fake-super is off.
            #[cfg(all(unix, feature = "xattr"))]
            store_effective_fake_super_if_requested(
                &metadata_options,
                metadata_options.fake_super_enabled(),
                destination,
                &backup_path,
                &source_meta,
            )?;
        }

        // upstream: backup.c:771-772,786-787,905-906,922-923,956-957 -
        // DEBUG_GTE(BACKUP, 1) emits one of HLINK/RENAME/DEVICE/SYMLINK/COPY
        // per success path. oc-rsync's local-copy executor prefers a
        // same-filesystem hard link, falls back to rename, then falls back to
        // copy or symlink recreation across filesystem boundaries.
        let destination_display = destination.display().to_string();
        match strategy {
            BackupStrategy::HardLink => trace_make_backup_hlink(&destination_display),
            BackupStrategy::Rename => trace_make_backup_rename(&destination_display),
            BackupStrategy::Copy => trace_make_backup_copy(&destination_display),
            BackupStrategy::Symlink => trace_make_backup_symlink(&destination_display),
            BackupStrategy::Device => trace_make_backup_device(&destination_display),
        }

        // upstream: backup.c:976 - rprintf(FINFO, "backed up %s to %s\n", fname, buf)
        // emits fname and buf as the rsync-relative paths (e.g. "deep/name1"),
        // not absolute filesystem paths. Strip the destination_root prefix so
        // the message matches upstream byte-for-byte and grep-by-relative-path
        // assertions in the upstream backup.test pass.
        let dest_root = self.destination_root();
        let destination_rel = destination.strip_prefix(dest_root).unwrap_or(destination);
        let backup_rel = backup_path
            .strip_prefix(dest_root)
            .unwrap_or(backup_path.as_path());
        info_log!(
            Backup,
            1,
            "backed up {} to {}",
            destination_rel.display(),
            backup_rel.display()
        );

        Ok(())
    }

    /// Backs up an entry the generator is about to replace with a new symlink,
    /// device or special. `false` means that the backup failed: that is
    /// reported, and the caller keeps the entry and goes on.
    ///
    /// upstream: rsync 3.5.3 generator.c `atomic_create()` - `if
    /// (!make_backup(fname, skip_atomic)) return 0`.
    pub(super) fn backup_before_create(
        &mut self,
        destination: &Path,
        relative: Option<&Path>,
        file_type: impl Into<fast_io::EntryFileType>,
    ) -> Result<bool, LocalCopyError> {
        self.generator_backup(destination, relative, file_type, false)
            .map(|failure| failure.is_none())
    }

    /// Backs up an entry the generator is about to delete. A failed backup is
    /// reported and its error returned: the entry must then stay.
    ///
    /// upstream: rsync 3.5.3 delete.c `delete_item_with_stat()` - `ok =
    /// make_backup(fbuf, True)`, and on failure `delete_file: make_backup(%s)
    /// failed` with `DR_FAILURE`.
    pub(super) fn backup_before_delete(
        &mut self,
        destination: &Path,
        relative: Option<&Path>,
        file_type: impl Into<fast_io::EntryFileType>,
    ) -> Result<Option<io::Error>, LocalCopyError> {
        let failure = self.generator_backup(destination, relative, file_type, true)?;
        if let Some(error) = &failure {
            let name = relative
                .or_else(|| destination.file_name().map(Path::new))
                .unwrap_or(destination);
            logging::escape::eprint_terminal_fmt(format_args!(
                "rsync: [generator] delete_file: make_backup({}) failed: {}",
                name.display().to_string().replace('\\', "/"),
                crate::local_copy::upstream_io_error(error),
            ));
        }
        Ok(failure)
    }

    /// [`Self::backup_existing_entry`] for the generator, which reports a
    /// failed backup and goes on where the receiver ends the run.
    fn generator_backup(
        &mut self,
        destination: &Path,
        relative: Option<&Path>,
        file_type: impl Into<fast_io::EntryFileType>,
        prefer_rename: bool,
    ) -> Result<Option<io::Error>, LocalCopyError> {
        let Err(error) = self.backup_existing_entry(
            destination,
            relative,
            file_type,
            prefer_rename,
            "generator",
        ) else {
            return Ok(None);
        };
        let failure = error.into_commit_failure()?;
        self.report_generator_backup_failure(&failure);
        Ok(Some(failure))
    }

    /// Prints why the generator could not make a backup and records it, so the
    /// run finishes `RERR_PARTIAL` (23).
    fn report_generator_backup_failure(&mut self, error: &io::Error) {
        use crate::commit_failure::{CommitOp, commit_op_destination, commit_op_failure};

        // upstream: rsync 3.5.3 backup.c backup_suffix_collision() - a plain
        // rprintf(), without role and errno.
        if let Some((op @ CommitOp::BackupCollision, path)) = commit_op_failure(error)
            && let Some(line) =
                op.failure_line(&crate::local_copy::full_fname(path), None, "", None)
        {
            logging::escape::eprint_terminal_line(&line);
            self.record_create_error();
            return;
        }
        let what = match commit_op_failure(error) {
            Some((CommitOp::BackupDir, root)) => {
                format!(
                    "backup mkdir {} failed",
                    crate::local_copy::full_fname(root)
                )
            }
            Some((CommitOp::BackupMkdir, dir)) => {
                format!(
                    "backup mkdir {} failed",
                    dir.strip_prefix(self.destination_root())
                        .unwrap_or(dir)
                        .display()
                )
            }
            Some((_, existing)) => {
                let backup = commit_op_destination(error).unwrap_or(existing);
                format!(
                    "keep_backup failed: {} -> \"{}\"",
                    crate::local_copy::full_fname(existing),
                    backup
                        .strip_prefix(self.destination_root())
                        .unwrap_or(backup)
                        .display()
                )
            }
            None => "keep_backup failed".to_owned(),
        };
        crate::local_copy::report_generator_failure(self, &what, error);
    }

    /// Settles a failed backup of a `--delay-updates` file: it is reported and
    /// the file keeps its old contents, but the run goes on.
    ///
    /// upstream: rsync 3.5.3 receiver.c `handle_delayed_updates()` - `if
    /// (make_backups > 0 && !make_backup(fname, False)) continue`.
    pub(super) fn settle_delayed_backup(
        &mut self,
        error: LocalCopyError,
    ) -> Result<(), LocalCopyError> {
        use crate::commit_failure::{commit_op_destination, commit_op_failure};

        let failure = error.into_commit_failure()?;
        if let Some((op, operand)) = commit_op_failure(&failure) {
            let backup = commit_op_destination(&failure);
            logging::escape::eprint_terminal_line(&op.skipped_backup_line(
                &crate::local_copy::full_fname(operand),
                backup.map(|path| path.strip_prefix(self.destination_root()).unwrap_or(path)),
                &crate::local_copy::upstream_io_error(&failure),
            ));
        }
        self.record_create_error();
        Ok(())
    }

    /// Backs up an existing regular destination file by COPYING it aside,
    /// leaving the destination inode in place for an `--inplace` rewrite.
    ///
    /// Unlike [`backup_existing_entry`](Self::backup_existing_entry), which
    /// renames the destination (moving its inode to the backup name), this
    /// duplicates the pre-transfer contents so the original inode stays put and
    /// is updated in place - the whole point of `--inplace`. Only used for
    /// regular-file inplace updates; other entries keep the rename path.
    ///
    /// upstream: backup.c make_backup() inplace copy path - the generator makes
    /// the backup a COPY (`generator.c:2766` `copy_file(fname, backupptr, ...)`,
    /// with the delta twin opening the backup at `generator.c:2806-2826`) BEFORE
    /// the receiver rewrites the destination in place. The inplace copy bypasses
    /// `make_backup()`, so it emits no `DEBUG_GTE(BACKUP, 1)` trace, but it still
    /// emits the `INFO_GTE(BACKUP, 1)` "backed up X to Y" line
    /// (`generator.c:2930-2933`).
    pub(super) fn backup_existing_entry_copy(
        &mut self,
        destination: &Path,
    ) -> Result<InplaceBackup, LocalCopyError> {
        let backup_path = compute_backup_path(
            self.destination_root(),
            destination,
            None,
            self.options.backup_directory(),
            self.options.backup_suffix(),
        );

        if let Some(parent) = backup_path.parent()
            && !parent.as_os_str().is_empty()
        {
            // upstream: backup.c:copy_valid_path() - create any new backup
            // subdirectories, mirroring the source dir attrs onto each and
            // clearing non-directory obstructions.
            let made = create_backup_parents(
                self.destination_root(),
                self.options.backup_directory(),
                self.options.backup_suffix(),
                parent,
                &self.metadata_options(),
                &self.backup_dir_cache,
            );
            // upstream: rsync 3.5.3 generator.c `recv_generator()`, label
            // `backup_failed` - only this file is left alone.
            if let Err(error) = made {
                let error = crate::commit_failure::attach_commit_op_between(
                    crate::commit_failure::CommitOp::Backup,
                    destination,
                    Some(&backup_path),
                    error,
                );
                self.report_generator_backup_failure(&error);
                return Ok(InplaceBackup::Refused);
            }
        }

        // upstream: generator.c:2809-2817 (delta) and util1.c:352-381 (the
        // whole-file copy_file()) - duplicate the pre-image; the destination
        // inode is left in place to be rewritten by the inplace writer. A
        // previous backup is unlinked and the new one created exclusively. The
        // backup path is operator-named, so it resolves through the ownership
        // walk - generator.c:2766 raises `operator_path_resolve` for exactly
        // this copy because it bypasses `make_backup()`.
        let source_meta = match copy_pre_image_to_backup(destination, &backup_path) {
            Ok(meta) => meta,
            // A vanished destination has nothing to back up, mirroring the
            // NotFound arm of the rename path (backup.c:make_backup returns 3).
            Err(failure)
                if failure.step == BackupCopyStep::Source
                    && failure.error.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(InplaceBackup::Vanished);
            }
            // upstream: generator.c:2809-2817 - `rsyserr(FERROR_XFER, errno,
            // "unlink %s" / "open %s", full_fname(backupptr))`, then `goto
            // cleanup`: the file is skipped and the run finishes with exit 23.
            // A failed close of the finished backup does the same (rsync 3.5.3
            // util1.c copy_file_from_fd()).
            Err(failure) => {
                let call = match failure.step {
                    BackupCopyStep::Unlink => "unlink",
                    BackupCopyStep::Create => "open",
                    BackupCopyStep::Close => "close failed on",
                    BackupCopyStep::Source | BackupCopyStep::Copy => {
                        return Err(LocalCopyError::io(
                            "create backup",
                            backup_path,
                            failure.error,
                        ));
                    }
                };
                crate::local_copy::report_generator_failure(
                    self,
                    &format!("{call} {}", crate::local_copy::full_fname(&backup_path)),
                    &failure.error,
                );
                return Ok(InplaceBackup::Refused);
            }
        };

        // upstream: generator.c:2926 set_file_attrs(backupptr, back_file, ...) -
        // the backup carries the source node's mode/owner/times. fs::copy
        // preserves only permissions, so reapply full metadata like the
        // cross-device COPY fallback in backup_existing_entry. The metadata is
        // the copied pre-image's own, read from its descriptor.
        {
            let metadata_options = self.metadata_options();
            let applied =
                ::metadata::apply_backup_metadata(&backup_path, &source_meta, &metadata_options);
            self.settle_set_file_attrs("generator", applied)?;
            // upstream: generator.c:2922 copy_xattrs() under --fake-super
            // re-records the source stat in `user.rsync.%stat`; no-op otherwise.
            #[cfg(all(unix, feature = "xattr"))]
            store_effective_fake_super_if_requested(
                &metadata_options,
                metadata_options.fake_super_enabled(),
                destination,
                &backup_path,
                &source_meta,
            )?;
        }

        // upstream: generator.c:2930-2933 - INFO_GTE(BACKUP, 1) "backed up X to
        // Y". No DEBUG_GTE(BACKUP) trace: the inplace copy bypasses make_backup().
        let dest_root = self.destination_root();
        let destination_rel = destination.strip_prefix(dest_root).unwrap_or(destination);
        let backup_rel = backup_path
            .strip_prefix(dest_root)
            .unwrap_or(backup_path.as_path());
        info_log!(
            Backup,
            1,
            "backed up {} to {}",
            destination_rel.display(),
            backup_rel.display()
        );

        Ok(InplaceBackup::Copied(backup_path))
    }

    /// Forcibly removes a type-conflicting destination entry (backing it up
    /// first if needed) to make room for an incoming item of a different type.
    ///
    /// upstream: generator.c:2610 recv_generator() clears the conflicting
    /// destination with `delete_item(fname, mode, del_opts | DEL_FOR_FILE)`.
    /// delete.c:350-366 `delete_item()` suppresses `log_delete()` and the
    /// `stats.deleted_files` bump whenever `flags & DEL_MAKE_ROOM` is set, so
    /// the make-room removal of the conflicting entry itself is silent and
    /// uncounted (unlike a genuine delete-pass deletion). When that entry is a
    /// directory, `delete_dir_contents()` (delete.c:186) recurses with
    /// DEL_MAKE_ROOM stripped, so its contents are itemized (`*deleting`) and
    /// counted like ordinary deletions while the directory node stays silent.
    pub(super) fn force_remove_destination(
        &mut self,
        destination: &Path,
        relative: Option<&Path>,
        metadata: &fast_io::EntryMetadata,
    ) -> Result<(), LocalCopyError> {
        let file_type = metadata.file_type();

        if self.mode.is_dry_run() {
            if file_type.is_dir() {
                self.record_make_room_contents(destination, relative)?;
            }
            self.register_progress();
            return Ok(());
        }

        // upstream: delete.c:323-325 - `delete_item()` (the callee behind
        // generator.c:2610's DEL_FOR_FILE removal) always calls
        // `make_backup(fbuf, True)`, so the hard-link tier is skipped here
        // exactly as it is for a genuine delete-pass removal.
        if let Some(error) = self.backup_before_delete(destination, relative, file_type)? {
            // The entry stays, so nothing can be created at its name.
            return Err(
                LocalCopyError::io("remove existing destination", destination, error).reported(),
            );
        }

        if file_type.is_dir() {
            self.record_make_room_contents(destination, relative)?;
        }

        let context = if file_type.is_dir() {
            "remove existing directory"
        } else {
            "remove existing destination"
        };

        let removal_result = if file_type.is_dir() {
            fs::remove_dir_all(destination)
        } else {
            fs::remove_file(destination)
        };

        match removal_result {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(LocalCopyError::io(
                    context,
                    destination.to_path_buf(),
                    error,
                ));
            }
        }

        self.register_progress();

        Ok(())
    }

    /// Itemizes and counts the contents of a conflicting directory that is
    /// being cleared to make room for an incoming item, mirroring upstream's
    /// `delete_dir_contents()` recursion (delete.c:151-265): the children are
    /// reported like delete-pass deletions (DEL_MAKE_ROOM stripped) while the
    /// directory node itself is removed silently by the caller.
    pub(crate) fn record_make_room_contents(
        &mut self,
        destination: &Path,
        relative: Option<&Path>,
    ) -> Result<(), LocalCopyError> {
        let mut subtree_path = destination.to_path_buf();
        let mut subtree_relative = relative.map_or_else(
            || destination.file_name().map_or_default(PathBuf::from),
            Path::to_path_buf,
        );
        record_directory_subtree(self, &mut subtree_path, &mut subtree_relative)?;
        Ok(())
    }
}

/// Whether a hard-link or rename into the backup area failed because the entry
/// to back up is gone. `ENOENT` can also name the backup side, so the entry is
/// looked at again.
///
/// upstream: rsync 3.5.3 delete.c `delete_item_with_stat()` - "ENOENT can name
/// the backup path rather than the original."
fn is_vanished(error: &io::Error, existing: &Path) -> bool {
    error.kind() == io::ErrorKind::NotFound
        && fast_io::destination_at::entry_metadata(existing)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Returns `true` when a hard-link or rename attempt into the backup area
/// failed because a stale entry already occupies `backup_path`.
///
/// upstream: `backup.c:857` - `link_or_rename()` fails with `EEXIST` or
/// `EISDIR` when the backup path is already occupied. Windows reports
/// renaming or linking onto an existing directory as `ERROR_ACCESS_DENIED`
/// (`PermissionDenied`) rather than `EEXIST`/`EISDIR`, so it is treated the
/// same way; [`remove_stale_backup_entry`]'s re-stat still gates removal on
/// the target actually existing, so a genuine permission error falls through
/// to the retry-and-fail path unchanged.
fn is_stale_backup_conflict(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::PermissionDenied
    )
}

/// Clears whatever occupies `backup_path` so a hard-link or rename retry can
/// land cleanly.
///
/// upstream: `backup.c:941-950` - `make_backup()` lstats the stale backup
/// target and calls `delete_item(...DEL_FOR_BACKUP | DEL_RECURSE)` before
/// retrying `link_or_rename()`.
fn remove_stale_backup_entry(backup_path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(backup_path) {
        Ok(meta) if meta.is_dir() => return fs::remove_dir_all(backup_path),
        Ok(_) => fs::remove_file(backup_path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// What [`CopyContext::backup_existing_entry_copy`] did with the pre-image of
/// an `--inplace` destination.
#[derive(Debug)]
pub(crate) enum InplaceBackup {
    /// The pre-image now lives at this path: the basis upstream names
    /// `FNAMECMP_BACKUP` (generator.c:2825).
    Copied(PathBuf),
    /// The destination vanished before it could be read; nothing was backed up.
    Vanished,
    /// The backup name could not be cleared or created, or the finished backup
    /// failed to close. Upstream's `unlink %s`, `open %s` or `close failed on
    /// %s` line was printed and the file must be skipped
    /// (generator.c:2809-2817 `goto cleanup`), finishing the run with exit 23.
    Refused,
}
