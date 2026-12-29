//! Symlink and hardlink creation from the received file list.
//!
//! Handles symbolic link creation (Unix-only with `--links`) and hardlink
//! creation (leader/follower via `hardlink_idx`). Protocol 28-29 entries are
//! normalized to use `hardlink_idx` and `hlink_first` during file list
//! reception, so this module handles both protocol versions uniformly.

#[cfg(not(unix))]
use std::fs;
use std::path::{Path, PathBuf};

use logging::{debug_log, info_log};
#[cfg(any(unix, windows))]
use metadata::{
    MetadataOptions, apply_symlink_metadata_from_entry,
    apply_symlink_metadata_from_entry_with_pre_transfer,
};
use protocol::flist::{trace_leader_is, trace_looking_for_leader, trace_virtual_first};

use crate::generator::ItemFlags;
use crate::receiver::ReceiverContext;
#[cfg(any(unix, windows))]
use crate::receiver::directory::obstacle::MakeWayFor;
#[cfg(any(unix, windows))]
use crate::receiver::transfer::Settled;

impl ReceiverContext {
    /// Reports whether a received symlink's mtime should be preserved.
    ///
    /// True when `--times` is active and `--omit-link-times` (`-J`) is not.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:745-747` - `set_file_attrs()` adds `ATTRS_SKIP_MTIME |
    ///   ATTRS_SKIP_ATIME | ATTRS_SKIP_CRTIME` when `omit_link_times &&
    ///   S_ISLNK(file->mode)`, so a symlink keeps its wall-clock creation time
    ///   instead of the sender-supplied mtime.
    /// - `options.c:3378-3379` - `-J` is packed into `server_options` only on a
    ///   push (`am_sender`), so on a pull the local receiver applies it itself.
    ///
    /// Mirrors the local-copy executor, which builds symlink options as
    /// `metadata_options.clone().preserve_times(false)` when
    /// `omit_link_times_enabled()` (engine `local_copy/executor/special/symlink.rs`).
    const fn preserve_symlink_times(&self) -> bool {
        self.config.flags.times && !self.config.flags.omit_link_times
    }

    /// Reports a symlink skipped by `--safe-links`.
    ///
    /// upstream: generator.c:2392-2399 - `if (INFO_GTE(NAME, 1))` gates the
    /// notice at the first -v level, worded `ignoring unsafe symlink "%s" ->
    /// "%s"`. On a server the FINFO text travels to the client as `MSG_INFO`
    /// (log.c:626 `rwrite()` when `am_server`); a client receiver prints
    /// it locally.
    #[cfg(any(unix, windows))]
    fn report_ignored_unsafe_symlink<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        relative_path: &Path,
        wire_target: &Path,
    ) {
        if !logging::info_gte(logging::InfoFlag::Name, 1) {
            return;
        }
        if self.config.connection.client_mode {
            info_log!(
                Name,
                1,
                "ignoring unsafe symlink \"{}\" -> \"{}\"",
                relative_path.display(),
                wire_target.display()
            );
        } else {
            let line = format!(
                "ignoring unsafe symlink \"{}\" -> \"{}\"\n",
                relative_path.display(),
                wire_target.display()
            );
            let _ = writer.send_msg_info(line.as_bytes());
        }
    }

    /// Creates symbolic links from the file list entries.
    ///
    /// Iterates through the received file list, finds symlink entries with
    /// `preserve_links` enabled, and creates them on the destination filesystem.
    /// Existing symlinks pointing to the correct target are skipped (quick-check).
    /// Existing files/symlinks at the destination path are removed before creation.
    ///
    /// Emits MSG_INFO itemize frames for each symlink created or found up-to-date
    /// when the daemon has itemize output enabled.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2388` - `if (preserve_links && ftype == FT_SYMLINK)`
    /// - `generator.c:2446` - `atomic_create(file, fname, sl, ...)`
    #[cfg(not(windows))]
    pub(in crate::receiver) fn create_symlinks<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.create_symlinks_in_range(
            0..self.file_list.len(),
            dest_dir,
            #[cfg(unix)]
            sandbox,
            writer,
        )
    }

    /// The entry's symlink target as upstream stores it in the file list.
    ///
    /// Decode-time target transforms, which every consumer (the --safe-links
    /// evaluation, the quick-check comparison, the create syscall and the
    /// daemon transfer log's `%L`) reads because upstream rewrites the target
    /// while decoding the file list and everything downstream reads the
    /// stored `F_SYMLINK(file)`:
    ///
    /// - upstream: flist.c:1318,1544-1547 - a receiver running with
    ///   `munge_symlinks` (a daemon module with `munge symlinks = yes`, or
    ///   --munge-links) prepends `/rsyncd-munged/` (rsync.h:36) so the on-disk
    ///   link cannot resolve outside the module root when followed.
    /// - upstream: flist.c:1576 - `if (sanitize_paths && !munge_symlinks &&
    ///   *bp) sanitize_path(bp, bp, "", lastdir_depth, SP_DEFAULT)`.
    ///   `sanitize_paths` is set only by a daemon server, for a module whose
    ///   path survives the chroot (clientserver.c:1107-1108). A module chrooted
    ///   to its own root, a pull client and a non-daemon receiver all store
    ///   the wire target verbatim. Measured against rsync 3.5.2: a chrooted
    ///   module keeps `/etc/passwd` and `../escape` byte-for-byte.
    #[cfg(unix)]
    pub(in crate::receiver) fn stored_symlink_target<'e>(
        &self,
        entry: &'e protocol::flist::FileEntry,
    ) -> Option<std::borrow::Cow<'e, Path>> {
        let wire_target = entry.link_target()?;
        Some(if self.config.munge_symlinks {
            std::borrow::Cow::Owned(apply_symlink_munge_prefix(wire_target))
        } else if self.config.sanitize_paths && !wire_target.as_os_str().is_empty() {
            std::borrow::Cow::Owned(sanitize_received_symlink_target(wire_target, entry.path()))
        } else {
            std::borrow::Cow::Borrowed(wire_target.as_path())
        })
    }

    /// The entry's symlink target as stored in the file list. The munge and
    /// sanitize transforms are byte-level unix rewrites, so other platforms
    /// store the wire target verbatim.
    #[cfg(not(unix))]
    pub(in crate::receiver) fn stored_symlink_target<'e>(
        &self,
        entry: &'e protocol::flist::FileEntry,
    ) -> Option<std::borrow::Cow<'e, Path>> {
        entry
            .link_target()
            .map(|target| std::borrow::Cow::Borrowed(target.as_path()))
    }

    /// [`create_symlinks`](Self::create_symlinks) restricted to the flat-index
    /// range `[range.start, range.end)`. Upstream creates each symlink inline
    /// as `recv_generator()` reaches it (generator.c:2388-2468), so a
    /// per-segment caller covers the whole list once the ranges tile it.
    #[cfg(unix)]
    pub(in crate::receiver) fn create_symlinks_in_range<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        range: std::ops::Range<usize>,
        dest_dir: &Path,
        sandbox: Option<&fast_io::DirSandbox>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        if !self.config.flags.links || self.config.flags.skip_dest_writes() {
            return Ok(());
        }

        let store = super::link_store::LinkStore::new(self.config.fake_super);
        let mut daemon_filters = self.daemon_filter_gate(dest_dir)?;
        let start = range.start;
        for (i, entry) in self.file_list[range].iter().enumerate() {
            let flist_idx = start + i;
            if !entry.is_symlink() {
                continue;
            }
            // upstream: generator.c:2040-2054 - the daemon filter is checked
            // before the symlink branch.
            if self.daemon_refuses_non_dir(daemon_filters.as_mut(), writer, entry)? {
                continue;
            }

            let relative_path = entry.path();
            let target = self
                .stored_symlink_target(entry)
                .unwrap_or(std::borrow::Cow::Borrowed(Path::new("")));
            let target: &Path = &target;

            // upstream: generator.c:2165-2220 - the existence gate precedes
            // the symlink branch and reads the pre-replace lstat.
            if self
                .skip_non_regular_by_existence_gate(
                    &mut *writer,
                    entry,
                    dest_dir,
                    &dest_dir.join(relative_path),
                )
                .is_some()
            {
                continue;
            }

            // upstream: generator.c:2391 - `if (safe_symlinks && unsafe_symlink(sl, fname))`
            // skips unsafe symlinks when --safe-links is set. The check stays
            // here (not in sanitize_file_list) to preserve protocol index
            // alignment with the sender. `sl` is the decoded target, i.e. the
            // post-munge/post-sanitize value: `unsafe_symlink()` (util1.c:1786)
            // rejects every absolute target and munging makes every target
            // absolute, so a munging receiver under --safe-links skips every
            // symlink - safe ones included - and the notice quotes the munged
            // target. Measured against rsync 3.5.1 (daemon push with
            // `munge symlinks = yes`, client --safe-links: every link skipped).
            if self.config.flags.safe_links
                && crate::symlink_safety::is_unsafe_symlink(target.as_os_str(), relative_path)
            {
                self.report_ignored_unsafe_symlink(writer, relative_path, target);
                continue;
            }

            let link_path = dest_dir.join(relative_path);
            // A hard link to a symlink whose target could not be converted has
            // no target. upstream: generator.c:2984 - atomic_create() creates the
            // symlink under a temporary name first, so its failure leaves the
            // destination as it was. Nothing may be cleared for it here.
            if entry.link_target().is_none() {
                let _ = self.emit_generator_error_xfer(
                    writer,
                    &format!(
                        "symlink {} -> \"\" failed",
                        self.full_fname_in_dest(dest_dir, &link_path)
                    ),
                    &std::io::Error::from_raw_os_error(fast_io::errno::ENOENT),
                );
                continue;
            }
            // Ensure parent directory exists for --relative paths, before the
            // alternate-basis link below needs it.
            // upstream: generator.c:2094-2111 - make_path() for relative_paths
            if let Some(parent) = link_path.parent() {
                let _ = super::dest_create_dir_all(sandbox, dest_dir, parent);
            }

            // upstream: generator.c:2448-2452 - the post-create itemize keeps
            // `statret == 0` when the replaced destination was itself a
            // symlink, diffing attributes against the pre-replace lstat; a
            // non-symlink obstacle has `statret` forced to -1 and an absent
            // destination arrives with it, so both render ITEM_IS_NEW.
            // Capture the old lstat before the obstacle is backed up/unlinked.
            let mut pre_replace_symlink_meta: Option<fast_io::EntryMetadata> = None;
            // Distinct from `pre_replace_symlink_meta` above, which stays
            // symlink-only because the post-create itemize must render a
            // non-symlink obstacle as ITEM_IS_NEW. `dest_mode()` makes no such
            // distinction: its `exists` is `statret == 0 && stype != FT_DIR`
            // (generator.c:2376), true for ANY non-directory that was here.
            let mut pre_replace_meta: Option<fast_io::EntryMetadata> = None;

            // upstream: generator.c:2446 - quick_check_ok(FT_SYMLINK, ...)
            if let Ok(existing_target) = store.read(sandbox, dest_dir, relative_path, &link_path) {
                if existing_target == *target {
                    // upstream: generator.c:2405-2409 - the up-to-date branch
                    // still calls `itemize(fname, file, ndx, 0, &sx, 0, 0, NULL)`.
                    // Compute the row from the pre-apply lstat so an mtime-only
                    // difference lights the `t` column (keep_time =
                    // !omit_link_times); `sx` was filled by `link_stat` before
                    // `set_file_attrs` runs, so this must precede the apply below.
                    let iflags = ItemFlags::from_raw(
                        self.existing_symlink_iflags(
                            entry,
                            &link_path,
                            super::dest_lstat(sandbox, dest_dir, &link_path, false)
                                .ok()
                                .as_ref(),
                        ),
                    );
                    // upstream: generator.c:2407 - even on the up-to-date branch
                    // `set_file_attrs(fname, file, &sx, NULL, maybe_ATTRS_REPORT)`
                    // still runs so a stale on-disk mtime is corrected.
                    // `MetadataOptions::new()` defaults `preserve_permissions`
                    // to true, so these two must be set from the real flags or
                    // every link silently takes `-p` semantics: upstream
                    // collapses the mode through `dest_mode()` at
                    // generator.c:2375-2378 whenever `-p` is off, and that runs
                    // for a link exactly as for any other type.
                    let symlink_options = MetadataOptions::new()
                        .preserve_permissions(self.config.flags.perms)
                        .preserve_executability(self.config.flags.preserve_executability)
                        .preserve_owner(self.config.flags.owner)
                        .preserve_group(self.config.flags.group)
                        .preserve_times(self.preserve_symlink_times())
                        .preserve_atimes(self.config.flags.atimes)
                        .numeric_ids(self.config.flags.numeric_ids.maps_numeric())
                        .fake_super(self.config.fake_super)
                        .super_mode(self.config.super_mode);
                    // upstream: rsync.c:set_file_attrs() - rsyserr(FERROR_XFER)
                    if let Err(error) =
                        apply_symlink_metadata_from_entry(&link_path, entry, &symlink_options)
                    {
                        let _ = self.emit_generator_attrs_failure(writer, dest_dir, &error);
                    }
                    let _ = self.emit_or_record_itemize(writer, flist_idx, &iflags, entry);
                    self.record_no_transfer_itemize(flist_idx, iflags.raw());
                    // upstream: rsync.c:854-872 set_file_attrs() - "%s is uptodate"
                    // at INFO_GTE(NAME, 2)
                    info_log!(Name, 2, "{} is uptodate", relative_path.display());
                    // upstream: generator.c:2414-2415
                    self.send_generator_success(writer, flist_idx, Settled::InPlace)?;
                    continue;
                }
                pre_replace_symlink_meta =
                    super::dest_lstat(sandbox, dest_dir, &link_path, false).ok();
                pre_replace_meta.clone_from(&pre_replace_symlink_meta);
                // upstream: generator.c:2446 atomic_create(..., DEL_FOR_SYMLINK)
                // - one decision for the obstacle: rmdir a directory, back up
                // or unlink anything else. The refusal is reported inside.
                if self
                    .make_way_for_replacement(
                        writer,
                        &link_path,
                        relative_path,
                        dest_dir,
                        sandbox,
                        MakeWayFor::Symlink,
                    )
                    .is_err()
                {
                    continue;
                }
            } else if let Ok(obstacle) =
                fast_io::lstat_via_sandbox_or_fallback(sandbox, dest_dir, relative_path, &link_path)
            {
                // upstream: generator.c:2446 atomic_create(..., DEL_FOR_SYMLINK)
                // for a non-symlink obstacle. The stat above only selects this
                // arm; `make_way_for_replacement` re-reads the type through the
                // same sandbox dirfd to decide between rmdir and backup/unlink.
                //
                // `dest_mode()`'s `exists` is `statret == 0 && stype != FT_DIR`
                // (generator.c:2376), so an obstacle of any non-directory type
                // still hands its own permission bits to the link that replaces
                // it; a directory obstacle takes the absent arm instead.
                if !obstacle.is_dir() {
                    pre_replace_meta = Some(obstacle);
                }
                if self
                    .make_way_for_replacement(
                        writer,
                        &link_path,
                        relative_path,
                        dest_dir,
                        sandbox,
                        MakeWayFor::Symlink,
                    )
                    .is_err()
                {
                    continue;
                }
            } else if !self.config.reference_directories.is_empty() {
                // upstream: generator.c:2418 - `else if (basis_dir[0] != NULL)`
                // is reached only when the destination is absent (`statret !=
                // 0`). An identical symlink in a `--compare-dest` basis leaves
                // the destination absent; a `--link-dest` basis is hard-linked.
                // The comparison target is the post-munge on-disk value, matching
                // the stored `F_SYMLINK(file)` upstream compares.
                let compare_opts = MetadataOptions::new()
                    .preserve_owner(self.config.flags.owner)
                    .preserve_group(self.config.flags.group)
                    .preserve_times(self.preserve_symlink_times())
                    .preserve_atimes(self.config.flags.atimes)
                    .numeric_ids(self.config.flags.numeric_ids.maps_numeric())
                    .fake_super(self.config.fake_super)
                    .super_mode(self.config.super_mode);
                if crate::receiver::quick_check::try_reference_dest_non(
                    entry,
                    dest_dir,
                    sandbox,
                    &self.config.reference_directories,
                    &crate::receiver::quick_check::NonRegularBasis::Symlink { target },
                    &compare_opts,
                    self.config.file_selection.modify_window,
                ) {
                    continue;
                }
            }

            // upstream: generator.c:2984 - atomic_create() -> do_symlink()
            //
            // The create is anchored at the sandbox dirfd or the verified
            // parent, so a TOCTOU swap on a mid-path component cannot
            // redirect it to an attacker-chosen parent.
            if let Err(e) = store.create(sandbox, dest_dir, relative_path, &link_path, target) {
                debug_log!(
                    Recv,
                    1,
                    "failed to create symlink {} -> {}: {}",
                    self.shown(&link_path).display(),
                    target.display(),
                    e
                );
                // Two errors are reported and skipped: a refused permission, and
                // a parent behind a symlink that leaves the destination. The old
                // entry behind such a symlink is refused as well, so nothing was
                // removed for it.
                //
                // Any other error ends the run. Upstream goes on after those
                // too (generator.c:2971-3011), because the old entry is still
                // in place. Here it is removed first, so a cause that lasts,
                // such as a full disk, would cost the old entry of every later
                // symlink.
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || fast_io::is_symlink_refusal(&e)
                {
                    // upstream: generator.c:2974-2975 - rsyserr(FERROR_XFER,
                    // errno, "symlink %s -> \"%s\" failed", full_fname(...),
                    // slnk). FERROR_XFER lifts the exit to RERR_PARTIAL (23).
                    let _ = self.emit_generator_error_xfer(
                        writer,
                        &format!(
                            "symlink {} -> \"{}\" failed",
                            self.full_fname_in_dest(dest_dir, &link_path),
                            target.display()
                        ),
                        &e,
                    );
                    continue;
                }
                return Err(e);
            }
            // upstream: generator.c:2447 - `set_file_attrs(fname, file, NULL, NULL, 0)`
            // runs immediately after `atomic_create` -> `do_symlink` so the new
            // symlink's mtime matches the sender-supplied value. Without this
            // step the receiver-created symlink wears the wall-clock time from
            // `symlinkat(2)`, breaking the `--copy-dest` parity that
            // `testsuite/alt-dest.test` enforces over SSH.
            // `preserve_permissions` defaults to true, so it must be set from
            // the real flags: without `-p` upstream feeds the link through
            // `dest_mode()` (generator.c:2375-2378) like every other type.
            // `pre_replace_meta` is that call's `sx.st` - read BEFORE
            // `atomic_create` unlinked whatever was here - so a replaced
            // destination still contributes its old bits to the `exists` arm,
            // and `None` marks the absent destination as new.
            let symlink_options = MetadataOptions::new()
                .preserve_permissions(self.config.flags.perms)
                .preserve_executability(self.config.flags.preserve_executability)
                .preserve_owner(self.config.flags.owner)
                .preserve_group(self.config.flags.group)
                .preserve_times(self.preserve_symlink_times())
                .preserve_atimes(self.config.flags.atimes)
                .numeric_ids(self.config.flags.numeric_ids.maps_numeric())
                .fake_super(self.config.fake_super)
                .super_mode(self.config.super_mode)
                .with_destination_is_new(pre_replace_meta.is_none());
            if let Err(error) = apply_symlink_metadata_from_entry_with_pre_transfer(
                &link_path,
                entry,
                &symlink_options,
                pre_replace_meta.as_ref(),
            ) {
                // upstream: rsync.c:set_file_attrs() - rsyserr(FERROR_XFER)
                let _ = self.emit_generator_attrs_failure(writer, dest_dir, &error);
            }
            // upstream: generator.c:2448-2453 - itemize after atomic_create
            // with base ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE: a replaced
            // symlink itemizes as a change against the pre-replace lstat
            // (`statret == 0`); an absent destination or a non-symlink
            // obstacle (`statret` forced to -1) renders the all-new row.
            let raw = self.itemize_existing_flags(
                entry,
                &link_path,
                pre_replace_symlink_meta.as_ref(),
                ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_REPORT_CHANGE,
            );
            let iflags = ItemFlags::from_raw(raw);
            let _ = self.emit_or_record_itemize(writer, flist_idx, &iflags, entry);
            self.record_no_transfer_itemize(flist_idx, iflags.raw());
            if raw & ItemFlags::ITEM_IS_NEW != 0 {
                // upstream: receiver.c:999-1008 - only an ITEM_IS_NEW row bumps
                // stats.created_files / created_symlinks.
                self.record_created(entry.mode());
            }
            // upstream: generator.c:2460-2464
            self.send_generator_success(writer, flist_idx, Settled::SymlinkCreated)?;
        }
        Ok(())
    }

    /// Materializes symbolic links from the file list on the Windows receiver.
    ///
    /// Deviation from upstream: native Windows has no POSIX symlink, so this
    /// mirrors the Unix path but routes creation through the safe
    /// `fast_io::win_symlink` helpers: a link whose target resolves to a
    /// directory is created as a real directory symbolic link, falling back to
    /// a junction when the process lacks the create-symlink privilege; a file
    /// link has no privilege-free equivalent, so a privilege refusal skips the
    /// entry with a warning and sets the soft-error flag so the transfer still
    /// finishes but exits `RERR_PARTIAL` (23). This matches the local-copy
    /// executor's `create_symlink` behaviour so a remote transfer to a Windows
    /// receiver no longer silently drops symlinks from the flist.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2388` - `if (preserve_links && ftype == FT_SYMLINK)`
    /// - `generator.c:2446` - `atomic_create(file, fname, sl, ...)`
    #[cfg(windows)]
    pub(in crate::receiver) fn create_symlinks<W: crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        dest_dir: &Path,
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.create_symlinks_in_range(0..self.file_list.len(), dest_dir, writer)
    }

    /// Windows [`create_symlinks`](Self::create_symlinks) restricted to the
    /// flat-index range `[range.start, range.end)`.
    #[cfg(windows)]
    pub(in crate::receiver) fn create_symlinks_in_range<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &mut self,
        range: std::ops::Range<usize>,
        dest_dir: &Path,
        writer: &mut W,
    ) -> std::io::Result<()> {
        if !self.config.flags.links || self.config.flags.skip_dest_writes() {
            return Ok(());
        }

        // A file-symlink privilege refusal is skipped per-entry; record it here
        // and fold it into `flist_io_error` after the loop so the immutable
        // borrow of `self.file_list` never overlaps the mutable field write.
        let mut unsupported_skip = false;

        let mut daemon_filters = self.daemon_filter_gate(dest_dir)?;
        let start = range.start;
        for (i, entry) in self.file_list[range].iter().enumerate() {
            let flist_idx = start + i;
            if !entry.is_symlink() {
                continue;
            }
            // upstream: generator.c:2040-2054 - see the unix arm above.
            if self.daemon_refuses_non_dir(daemon_filters.as_mut(), writer, entry)? {
                continue;
            }

            let wire_target = match entry.link_target() {
                Some(t) => t,
                None => continue,
            };

            let relative_path = entry.path();

            // upstream: flist.c:1318,1544-1547 - prepend the `/rsyncd-munged/`
            // prefix at decode time when the daemon enabled `munge symlinks`,
            // so the on-disk link cannot resolve outside the module root when
            // followed.
            let munged: std::path::PathBuf;
            let target: &std::path::Path = if self.config.munge_symlinks {
                munged = std::path::PathBuf::from(::metadata::munge_symlink(
                    &wire_target.to_string_lossy(),
                ));
                munged.as_path()
            } else {
                wire_target.as_path()
            };

            // upstream: generator.c:2165-2220 - the existence gate precedes
            // the symlink branch and reads the pre-replace lstat.
            if self
                .skip_non_regular_by_existence_gate(
                    &mut *writer,
                    entry,
                    dest_dir,
                    &dest_dir.join(relative_path),
                )
                .is_some()
            {
                continue;
            }

            // upstream: generator.c:2391 - skip unsafe symlinks when
            // --safe-links. Mirrors the Unix arm: the operand is the decoded
            // (post-munge) target, so a munging receiver skips every symlink -
            // the munge prefix itself is the absolute path the check refuses.
            if self.config.flags.safe_links
                && crate::symlink_safety::is_unsafe_symlink(target.as_os_str(), relative_path)
            {
                self.report_ignored_unsafe_symlink(writer, relative_path, target);
                continue;
            }

            let link_path = dest_dir.join(relative_path);

            // upstream: generator.c:2448-2452 - the post-create itemize keeps
            // `statret == 0` when the replaced destination was itself a
            // symlink, diffing attributes against the pre-replace lstat; a
            // non-symlink obstacle has `statret` forced to -1 and an absent
            // destination arrives with it, so both render ITEM_IS_NEW.
            let mut pre_replace_symlink_meta: Option<fast_io::EntryMetadata> = None;
            // Distinct from `pre_replace_symlink_meta` above, which stays
            // symlink-only because the post-create itemize must render a
            // non-symlink obstacle as ITEM_IS_NEW. `dest_mode()` makes no such
            // distinction: its `exists` is `statret == 0 && stype != FT_DIR`
            // (generator.c:2376), true for ANY non-directory that was here.
            let mut pre_replace_meta: Option<fast_io::EntryMetadata> = None;

            // upstream: generator.c:2446 - quick_check_ok(FT_SYMLINK, ...)
            if let Ok(existing_target) = fast_io::read_link_target(&link_path) {
                if existing_target == *target {
                    // upstream: generator.c:2405-2409 - the up-to-date branch
                    // still calls `itemize(fname, file, ndx, 0, &sx, 0, 0, NULL)`.
                    // Compute the row from the pre-apply lstat so an mtime-only
                    // difference lights the `t` column (keep_time =
                    // !omit_link_times); `sx` was filled by `link_stat` before
                    // `set_file_attrs` runs, so this must precede the apply below.
                    let iflags = ItemFlags::from_raw(
                        self.existing_symlink_iflags(
                            entry,
                            &link_path,
                            fs::symlink_metadata(&link_path)
                                .ok()
                                .map(fast_io::EntryMetadata::from)
                                .as_ref(),
                        ),
                    );
                    // upstream: generator.c:2407 - refresh metadata even when the
                    // link is already up-to-date so a stale mtime is corrected.
                    // `MetadataOptions::new()` defaults `preserve_permissions`
                    // to true, so these two must be set from the real flags or
                    // every link silently takes `-p` semantics: upstream
                    // collapses the mode through `dest_mode()` at
                    // generator.c:2375-2378 whenever `-p` is off, and that runs
                    // for a link exactly as for any other type.
                    let symlink_options = MetadataOptions::new()
                        .preserve_permissions(self.config.flags.perms)
                        .preserve_executability(self.config.flags.preserve_executability)
                        .preserve_owner(self.config.flags.owner)
                        .preserve_group(self.config.flags.group)
                        .preserve_times(self.preserve_symlink_times())
                        .preserve_atimes(self.config.flags.atimes)
                        .numeric_ids(self.config.flags.numeric_ids.maps_numeric())
                        .fake_super(self.config.fake_super)
                        .super_mode(self.config.super_mode);
                    // upstream: rsync.c:set_file_attrs() - rsyserr(FERROR_XFER)
                    if let Err(error) =
                        apply_symlink_metadata_from_entry(&link_path, entry, &symlink_options)
                    {
                        let _ = self.emit_generator_attrs_failure(writer, dest_dir, &error);
                    }
                    let _ = self.emit_or_record_itemize(writer, flist_idx, &iflags, entry);
                    self.record_no_transfer_itemize(flist_idx, iflags.raw());
                    // upstream: rsync.c:854-872 set_file_attrs() - "%s is uptodate"
                    // at INFO_GTE(NAME, 2)
                    info_log!(Name, 2, "{} is uptodate", relative_path.display());
                    // upstream: generator.c:2414-2415
                    self.send_generator_success(writer, flist_idx, Settled::InPlace)?;
                    continue;
                }
                pre_replace_symlink_meta = fs::symlink_metadata(&link_path)
                    .ok()
                    .map(fast_io::EntryMetadata::from);
                pre_replace_meta.clone_from(&pre_replace_symlink_meta);
                // upstream: generator.c:2446 atomic_create(..., DEL_FOR_SYMLINK).
                if self
                    .make_way_for_replacement(
                        writer,
                        &link_path,
                        relative_path,
                        dest_dir,
                        MakeWayFor::Symlink,
                    )
                    .is_err()
                {
                    continue;
                }
            } else if let Ok(obstacle) = fs::symlink_metadata(&link_path) {
                // upstream: generator.c:2446 atomic_create(..., DEL_FOR_SYMLINK)
                // for a non-symlink obstacle. `dest_mode()`'s `exists` is
                // `statret == 0 && stype != FT_DIR` (generator.c:2376), so a
                // non-directory obstacle still supplies the replacement link's
                // permission bits.
                if !obstacle.is_dir() {
                    pre_replace_meta = Some(fast_io::EntryMetadata::from(obstacle));
                }
                if self
                    .make_way_for_replacement(
                        writer,
                        &link_path,
                        relative_path,
                        dest_dir,
                        MakeWayFor::Symlink,
                    )
                    .is_err()
                {
                    continue;
                }
            }

            // Ensure parent directory exists for --relative paths.
            // upstream: generator.c:2094-2111 - make_path() for relative_paths
            if let Some(parent) = link_path.parent() {
                let _ = fs::create_dir_all(parent);
            }

            // upstream: generator.c:2984 - atomic_create() -> do_symlink().
            if let Err(e) = create_windows_symlink(target, &link_path) {
                // A Windows file symbolic link cannot be created without
                // privilege and has no junction fallback (directory links do
                // fall back inside the helper). Skip it with a warning and a
                // soft error so the transfer still finishes but exits
                // RERR_PARTIAL (23), matching upstream's FERROR_XFER handling.
                if fast_io::is_unprivileged_symlink_error(&e) {
                    info_log!(
                        Nonreg,
                        1,
                        "skipping symlink \"{}\" -> \"{}\" (symlink creation requires Administrator or Developer Mode)",
                        relative_path.display(),
                        target.display()
                    );
                    unsupported_skip = true;
                    continue;
                }
                debug_log!(
                    Recv,
                    1,
                    "failed to create symlink {} -> {}: {}",
                    self.shown(&link_path).display(),
                    target.display(),
                    e
                );
                return Err(e);
            }

            // upstream: generator.c:2447 - set_file_attrs() runs immediately
            // after atomic_create -> do_symlink so the new link's mtime matches
            // the sender-supplied value.
            // `preserve_permissions` defaults to true, so it must be set from
            // the real flags: without `-p` upstream feeds the link through
            // `dest_mode()` (generator.c:2375-2378) like every other type.
            // `pre_replace_meta` is that call's `sx.st` - read BEFORE
            // `atomic_create` unlinked whatever was here - so a replaced
            // destination still contributes its old bits to the `exists` arm,
            // and `None` marks the absent destination as new.
            let symlink_options = MetadataOptions::new()
                .preserve_permissions(self.config.flags.perms)
                .preserve_executability(self.config.flags.preserve_executability)
                .preserve_owner(self.config.flags.owner)
                .preserve_group(self.config.flags.group)
                .preserve_times(self.preserve_symlink_times())
                .preserve_atimes(self.config.flags.atimes)
                .numeric_ids(self.config.flags.numeric_ids.maps_numeric())
                .fake_super(self.config.fake_super)
                .super_mode(self.config.super_mode)
                .with_destination_is_new(pre_replace_meta.is_none());
            if let Err(error) = apply_symlink_metadata_from_entry_with_pre_transfer(
                &link_path,
                entry,
                &symlink_options,
                pre_replace_meta.as_ref(),
            ) {
                // upstream: rsync.c:set_file_attrs() - rsyserr(FERROR_XFER)
                let _ = self.emit_generator_attrs_failure(writer, dest_dir, &error);
            }
            // upstream: generator.c:2448-2453 - itemize after atomic_create
            // with base ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE: a replaced
            // symlink itemizes as a change against the pre-replace lstat
            // (`statret == 0`); an absent destination or a non-symlink
            // obstacle (`statret` forced to -1) renders the all-new row.
            let raw = self.itemize_existing_flags(
                entry,
                &link_path,
                pre_replace_symlink_meta.as_ref(),
                ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_REPORT_CHANGE,
            );
            let iflags = ItemFlags::from_raw(raw);
            let _ = self.emit_or_record_itemize(writer, flist_idx, &iflags, entry);
            self.record_no_transfer_itemize(flist_idx, iflags.raw());
            if raw & ItemFlags::ITEM_IS_NEW != 0 {
                // upstream: receiver.c:999-1008 - only an ITEM_IS_NEW row bumps
                // stats.created_files / created_symlinks.
                self.record_created(entry.mode());
            }
            // upstream: generator.c:2460-2464
            self.send_generator_success(writer, flist_idx, Settled::SymlinkCreated)?;
        }

        if unsupported_skip {
            // upstream: cleanup.c:236-237 - the FERROR_XFER from a failed
            // symlink sets got_xfer_error, which lifts the exit to RERR_PARTIAL.

            self.flist_io_error |= crate::generator::io_error_flags::IOERR_GENERAL;
        }
        Ok(())
    }

    /// No-op on platforms that are neither Unix nor Windows.
    #[cfg(not(any(unix, windows)))]
    pub(in crate::receiver) fn create_symlinks_in_range<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        _range: std::ops::Range<usize>,
        _dest_dir: &Path,
        _writer: &mut W,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// Resolves the on-disk hard-link target for a group, promoting the next
    /// present member when the recorded leader never materialized on disk.
    ///
    /// The receiver only transfers a group's leader (`hlink_first`); followers
    /// are hard-linked to it afterwards. When the leader's own transfer is
    /// skipped or errors, its destination is absent and it must not be used as
    /// a link source. This mirrors upstream `hlink.c` exactly:
    ///
    /// - `skip_hard_link()` (hlink.c:618-645) sets `FLAG_SKIP_HLINK` on a
    ///   member that was not transferred.
    /// - `check_prior()` (hlink.c:260-302) walks the group's `F_HL_PREV` chain
    ///   past every `FLAG_SKIP_HLINK` member to find the next still-present one.
    /// - `hard_link_check()` (hlink.c:320-331) promotes that member to the
    ///   group's "virtual first" link source.
    ///
    /// Returns the promoted leader's path - recording it in the tracker so the
    /// remaining followers reuse it - or `None` when no member of the group
    /// materialized on disk.
    ///
    /// The walk past the recorded leader runs only with `any_present_member`,
    /// which batch replay and groups of symlinks, devices and special files
    /// set. A live group of regular files links to a recorded member or to
    /// nothing: a member that merely exists was neither produced nor verified
    /// by this run.
    ///
    /// `file_list` is the prefix up to the caller's range end: upstream
    /// `check_prior()` only ever walks members before the follower, and a
    /// reclaimed segment's entries carry no `hardlink_idx`, so they are skipped
    /// and the tracker's recorded path stands in for them (upstream keeps the
    /// finished name in `prior_hlinks`: stored at hlink.c:571-598, read by
    /// `check_prior()` at hlink.c:288-299).
    fn promote_hardlink_leader(
        file_list: &[protocol::flist::FileEntry],
        tracker: &mut engine::HardlinkApplyTracker,
        gnum: u32,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        any_present_member: bool,
    ) -> Option<PathBuf> {
        // A previously recorded leader is only valid while its file is still
        // present (its transfer may have errored after we recorded it).
        if let Some(recorded) = tracker.leader_path(gnum)
            && super::dest_entry_exists(
                #[cfg(unix)]
                sandbox,
                dest_dir,
                recorded,
            )
        {
            return Some(recorded.to_path_buf());
        }
        // A live transfer of regular files records every member it produced
        // or verified before linking. A member that merely exists is
        // neither: its data is whatever an earlier run left, so it is never
        // a link source.
        if !any_present_member {
            return None;
        }
        // upstream: hlink.c:266-279 - walk the group in list (ndx) order and
        // promote the first member whose file materialized on disk.
        for member in file_list {
            if member.hardlink_idx() != Some(gnum) {
                continue;
            }
            let relative_path = member.path();
            let candidate = if relative_path.as_os_str() == "." {
                dest_dir.to_path_buf()
            } else {
                dest_dir.join(relative_path)
            };
            if super::dest_entry_exists(
                #[cfg(unix)]
                sandbox,
                dest_dir,
                &candidate,
            ) {
                tracker.record_leader(gnum, candidate.clone());
                return Some(candidate);
            }
        }
        None
    }

    /// Links `link_path` to its group's recorded leader and returns the
    /// leader's path, for the usual follower: a name that does not exist yet
    /// beside a leader that does. One stat of the name and the link itself
    /// replace the stat of the leader, the parent lookup and the link, and
    /// the stat is skipped too when `name_known_free` says the itemize pass
    /// already found the name missing.
    ///
    /// `None` when no leader is recorded, when the name is the leader itself
    /// or already exists, or when the link fails for any reason - the leader
    /// or the parent directory is missing, the filesystem refuses. The caller
    /// then takes the checked path, which stats both ends, makes way, creates
    /// the parent and reports, exactly as it does without this attempt. A
    /// link that succeeds needed none of those answers.
    ///
    /// upstream: hlink.c:228-267 maybe_hard_link() - the same end state as
    /// its stat-then-link for a missing name.
    fn link_to_recorded_leader(
        tracker: &engine::HardlinkApplyTracker,
        gnum: u32,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        relative_path: &Path,
        link_path: &Path,
        name_known_free: bool,
    ) -> Option<PathBuf> {
        let leader = tracker.leader_path(gnum)?;
        if leader == link_path {
            return None;
        }
        if !name_known_free {
            #[cfg(unix)]
            let name_taken =
                fast_io::lstat_via_sandbox_or_fallback(sandbox, dest_dir, relative_path, link_path);
            #[cfg(not(unix))]
            let name_taken = std::fs::symlink_metadata(link_path);
            if !matches!(name_taken, Err(ref e) if e.kind() == std::io::ErrorKind::NotFound) {
                return None;
            }
        }
        #[cfg(unix)]
        let linked = fast_io::linkat_via_sandbox_or_fallback(
            sandbox,
            leader,
            dest_dir,
            relative_path,
            link_path,
        );
        #[cfg(not(unix))]
        let linked = {
            let _ = (dest_dir, relative_path);
            fast_io::hard_link(leader, link_path)
        };
        linked.ok().map(|()| leader.to_path_buf())
    }

    /// Creates hard links for hardlink follower entries after the leader has been transferred.
    ///
    /// Hardlinked files are grouped by a shared `hardlink_idx`. The first file in
    /// each group (the "leader", with `hlink_first = true`) is transferred normally.
    /// Subsequent files ("followers") are created as hard links to the leader's
    /// destination path instead of being transferred independently.
    ///
    /// This method works uniformly for both protocol versions:
    /// - Protocol 30+: `hardlink_idx` and `hlink_first` come from the wire encoding
    /// - Protocol 28-29: `normalize_pre30_hardlinks()` assigns synthetic
    ///   `hardlink_idx` and `hlink_first` from (dev, ino) pairs during file list
    ///   reception, so both versions use the same leader/follower logic here.
    ///
    /// Uses `HardlinkApplyTracker` for leader path tracking and deferred follower
    /// resolution. Leaders committed during pipelined transfer are already recorded
    /// in the tracker; this method records any remaining leaders (e.g., files that
    /// matched quick-check and were not transferred) and links all followers.
    ///
    /// # Upstream Reference
    ///
    /// - `hlink.c:hard_link_check()` - skips followers, links to leader
    /// - `hlink.c:finish_hard_link()` - creates links after leader transfer completes
    /// - `generator.c:2383-2385` - `F_HLINK_NOT_FIRST` check before `hard_link_check()`
    pub(in crate::receiver) fn create_hardlinks<W: crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.create_hardlinks_in_range(
            0..self.file_list.len(),
            dest_dir,
            #[cfg(unix)]
            sandbox,
            writer,
        )?;
        // Resolve any remaining deferred followers from incremental commits.
        // upstream: hlink.c:finish_hard_link() - final pass
        if let Some(tracker) = self.hardlink_tracker.as_mut()
            && self.config.flags.hard_links
            && !self.config.flags.skip_dest_writes()
        {
            let (linked, errors) = tracker.resolve_deferred();
            if linked > 0 {
                debug_log!(Recv, 2, "resolved {} deferred hardlink followers", linked);
            }
            for (path, err) in errors {
                debug_log!(
                    Recv,
                    1,
                    "failed to resolve deferred hardlink {}: {}",
                    self.shown(&path).display(),
                    err
                );
            }
        }
        Ok(())
    }

    /// [`create_hardlinks`](Self::create_hardlinks) restricted to the
    /// flat-index range `[range.start, range.end)`, without the final
    /// deferred-follower drain (the whole-list wrapper runs it once, after the
    /// last range).
    ///
    /// A leader in an earlier range is resolved through the
    /// `HardlinkApplyTracker` path recorded when that range was processed, never
    /// by reading its (possibly reclaimed) file-list entry - the counterpart of
    /// upstream's `prior_hlinks` gnum table (created hlink.c:125-145, named by
    /// `finish_hard_link()` hlink.c:571-598, read by `check_prior()` hlink.c:288-299),
    /// which keeps a finished leader's name after `flist_free()` drops its
    /// segment.
    pub(in crate::receiver) fn create_hardlinks_in_range<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &mut self,
        range: std::ops::Range<usize>,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        if !self.config.flags.hard_links || self.config.flags.skip_dest_writes() {
            return Ok(());
        }

        // Protocol 30+: use HardlinkApplyTracker for leader/follower resolution.
        // Take the tracker temporarily to avoid borrow conflicts with itemize emission.
        //
        // Captured before the tracker borrow: batch replay (`--read-batch`) must
        // reconstruct whichever member the recorded stream transferred, which -
        // for a batch produced by upstream, or by oc after the sorted-last fix -
        // is the sorted-LAST member (FLAG_HLINK_LAST), not the sorted-first
        // hlink_first one. On the live path the generator makes hlink_first the
        // transferred member, so the second-pass rule stays keyed to it there.
        let local_replay = self.local_replay;
        let mut daemon_filters = self.daemon_filter_gate(dest_dir)?;
        if let Some(mut tracker) = self.hardlink_tracker.take() {
            // First pass: ensure all leaders are recorded in the tracker.
            // Leaders committed during pipelined transfer are already recorded;
            // this covers leaders that matched quick-check (not transferred) or
            // were processed via the sync path.
            let verified = self.hardlink_verified.borrow();
            for (offset, entry) in self.file_list[range.clone()].iter().enumerate() {
                // A group of regular files links to the first member this
                // run produced or verified - its first member, or the one
                // that stood in for it when the generator skipped that one
                // (hlink.c:320-331). Batch replay keeps the recorded stream's
                // first member, and so does a group of symlinks, devices or
                // special files, which their own passes create.
                let leads = if local_replay || !entry.is_file() {
                    entry.hlink_first()
                } else {
                    entry.hlinked() && verified.contains(range.start + offset)
                };
                if leads {
                    let gnum = match entry.hardlink_idx() {
                        Some(idx) => idx,
                        None => continue,
                    };
                    // Skip if already recorded during pipelined commit.
                    if tracker.leader_path(gnum).is_some() {
                        continue;
                    }
                    let relative_path = entry.path();
                    let dest_path = if relative_path.as_os_str() == "." {
                        dest_dir.to_path_buf()
                    } else {
                        dest_dir.join(relative_path)
                    };
                    // upstream: hlink.c:618-645 skip_hard_link() sets
                    // FLAG_SKIP_HLINK on a group member that was not transferred
                    // (e.g. its own transfer errored), and check_prior()
                    // (hlink.c:260-302) then refuses it as a link source. The
                    // leader is recorded here without asking whether its file
                    // is still there: a link to an absent one fails, and the
                    // checked path then looks at the recorded leader itself.
                    // No deferred followers expected here since we process
                    // followers in the second pass below.
                    let _ = tracker.record_leader(gnum, dest_path);
                }
            }
            drop(verified);

            // Second pass: link every non-source member to the group's source.
            //
            // A hlink_first member that materialized on disk is the group's
            // source, so it is always skipped. An ABSENT hlink_first member is
            // linked to the materialized member only during batch replay: the
            // recorded stream fixes which member carries the single payload, and
            // upstream ships it under the sorted-LAST member (FLAG_HLINK_LAST),
            // so the sorted-first leader is absent and must be linked like any
            // follower (upstream: hlink.c:510-599 finish_hard_link() links every
            // non-transferred member to the one that completed). On the live path
            // an absent hlink_first member instead means its own transfer was
            // skipped/errored (FLAG_SKIP_HLINK), which must not be resurrected -
            // so that path keeps skipping every hlink_first member unchanged.
            let start = range.start;
            for (i, entry) in self.file_list[range.clone()].iter().enumerate() {
                let follower_ndx = start + i;
                if !entry.hlinked() {
                    continue;
                }
                // A hlink_first member is the group's source on the LIVE
                // path (its own transfer either completed or was
                // skipped/errored - FLAG_SKIP_HLINK - and must not be
                // resurrected), so keep skipping it there. During batch replay
                // the data-holder is stream-dictated (the sorted-last member,
                // recorded at commit above), so let a hlink_first member fall
                // through to promote_hardlink_leader() + the self-link guard: if
                // it IS the recorded data-holder the guard skips it, otherwise
                // (an absent or stale pre-existing sorted-first member) it is
                // re-linked to the fresh data-holder like any follower.
                if entry.hlink_first()
                    && !local_replay
                    && !self.hardlink_first_awaits_link(follower_ndx, entry)
                {
                    continue;
                }
                // upstream: hlink.c:618-631 skip_hard_link() - a member the
                // generator skipped (FLAG_SKIP_HLINK) is left as it is.
                if self.hardlink_skipped.borrow().contains(follower_ndx) {
                    continue;
                }
                // A symlink without a target was not created, and whatever the
                // destination holds under the group's names is not its source.
                if entry.is_symlink() && entry.link_target().is_none() {
                    continue;
                }
                // upstream: generator.c:2040-2054 - a follower is refused by
                // the daemon filter before hard_link_check() links it.
                if self.daemon_refuses_non_dir(daemon_filters.as_mut(), writer, entry)? {
                    continue;
                }
                if self.existing_only_skips_follower(entry, dest_dir) {
                    self.emit_existence_skip_notice(
                        writer,
                        entry,
                        dest_dir,
                        engine::existence_gate::ExistenceSkip::NotCreatingNew,
                        || "",
                    );
                    continue;
                }
                let leader_idx = match entry.hardlink_idx() {
                    Some(idx) => idx,
                    None => continue,
                };

                let entry_name = entry.path().display().to_string();
                let relative_path = entry.path();
                let link_path = dest_dir.join(relative_path);
                let linked_at_once = Self::link_to_recorded_leader(
                    &tracker,
                    leader_idx,
                    dest_dir,
                    #[cfg(unix)]
                    sandbox,
                    relative_path,
                    &link_path,
                    self.hardlink_free_names.borrow().contains(follower_ndx),
                );
                let leader_recorded = tracker.leader_path(leader_idx).is_some();
                let promoted = match linked_at_once.clone() {
                    Some(leader) => Some(leader),
                    None => Self::promote_hardlink_leader(
                        &self.file_list[..range.end],
                        &mut tracker,
                        leader_idx,
                        dest_dir,
                        #[cfg(unix)]
                        sandbox,
                        local_replay || !entry.is_file(),
                    ),
                };
                let leader_path = match promoted {
                    Some(p) => p,
                    None => {
                        // upstream: hlink.c:320-331 - when every prior member of
                        // the group carries FLAG_SKIP_HLINK (their transfers were
                        // skipped or errored) check_prior() returns no leader and
                        // hard_link_check() treats the member as a "virtual
                        // first" that upstream would transfer anew. In this
                        // post-transfer apply pass there is no data left to link,
                        // so the group is left unlinked. A group no member of
                        // which was produced or verified adds no error of its
                        // own: a deliberate skip (--max-size) is not one, and
                        // a failed transfer has already reported itself. A
                        // recorded leader that has gone missing is a soft I/O
                        // error (IOERR_GENERAL -> RERR_PARTIAL, exit 23).
                        trace_virtual_first(follower_ndx as i32, &entry_name, leader_idx as i32);
                        debug_log!(
                            Recv,
                            1,
                            "hardlink group {} has no leader materialized on disk; leaving follower {} unlinked",
                            leader_idx,
                            entry.name()
                        );
                        if leader_recorded {
                            self.flist_io_error |= crate::generator::io_error_flags::IOERR_GENERAL;
                        }
                        continue;
                    }
                };
                // upstream: hlink.c:320-401 hard_link_check() DEBUG_GTE(HLINK, 2) emissions
                // Pre-resolution diagnostic plus the final `leader is` message.
                trace_looking_for_leader(follower_ndx as i32, &entry_name, leader_idx as i32);
                trace_leader_is(
                    follower_ndx as i32,
                    &entry_name,
                    leader_idx as i32,
                    leader_idx as i32,
                    &self.shown(&leader_path).display().to_string(),
                );

                if linked_at_once.is_none() {
                    // The promoted "virtual first" (hlink.c:320-331) can be this
                    // very follower when its own file is the only group member that
                    // materialized on disk. There is nothing to link a file to
                    // itself, and removing it to re-link would destroy the group's
                    // sole copy. The Unix quick-check below catches this via a
                    // dev/ino match, but Windows metadata exposes no inode, so guard
                    // the self-link case explicitly on every platform.
                    if link_path == leader_path {
                        continue;
                    }

                    // Quick-check: if destination already hard-links to the leader, skip.
                    //
                    // The `link_path` stat goes through the sandbox
                    // dirfd via `fstatat(AT_SYMLINK_NOFOLLOW)` when the
                    // sandbox is plumbed and the relative path is a single
                    // component. The `leader_path` is owned by the receiver-
                    // managed `HardlinkApplyTracker` (it may live under a
                    // different parent than `dest_dir` for cross-segment
                    // hardlinks) and stays on the path-based stat for now.
                    #[cfg(unix)]
                    let link_meta_outcome = fast_io::lstat_via_sandbox_or_fallback(
                        sandbox,
                        dest_dir,
                        relative_path,
                        &link_path,
                    );
                    #[cfg(not(unix))]
                    let link_meta_outcome = fs::symlink_metadata(&link_path);
                    if let Ok(link_meta) = link_meta_outcome {
                        #[cfg(unix)]
                        let leader_meta_outcome =
                            super::dest_lstat(sandbox, dest_dir, &leader_path, false);
                        #[cfg(not(unix))]
                        let leader_meta_outcome = fs::symlink_metadata(&leader_path);
                        if let Ok(leader_meta) = leader_meta_outcome {
                            #[cfg(unix)]
                            {
                                if link_meta.dev() == leader_meta.dev()
                                    && link_meta.ino() == leader_meta.ino()
                                {
                                    // upstream: hlink.c:232-236 - an up-to-date
                                    // hardlink follower itemizes with
                                    // ITEM_LOCAL_CHANGE | ITEM_XNAME_FOLLOWS and an
                                    // empty xname. log.c:1019-1020 renders column 0 as
                                    // 'h' (LOCAL_CHANGE + XNAME_FOLLOWS), and the
                                    // empty xname suppresses the ` => ` suffix
                                    // (log.c:956 / itemize.rs:192 gate on a
                                    // non-empty name).
                                    let iflags = ItemFlags::from_raw(
                                        ItemFlags::ITEM_LOCAL_CHANGE
                                            | ItemFlags::ITEM_XNAME_FOLLOWS,
                                    );
                                    let _ = self.emit_itemize_indexed(
                                        writer,
                                        follower_ndx,
                                        &iflags,
                                        entry,
                                        None,
                                    );
                                    // upstream: hlink.c:237-238 - "%s is uptodate"
                                    // emitted at INFO_GTE(NAME, 2) when the
                                    // destination already hard-links to the leader.
                                    info_log!(Name, 2, "{} is uptodate", relative_path.display());
                                    continue;
                                }
                            }
                            #[cfg(not(unix))]
                            {
                                let _ = (&link_meta, leader_meta);
                            }
                        }
                        // upstream: hlink.c:244 maybe_hard_link() -> generator.c:2951-2965
                        // atomic_create(..., DEL_FOR_FILE) - one decision for the
                        // obstacle: rmdir a directory, back up or unlink anything
                        // else. The refusal is reported inside.
                        //
                        // DEVIATION: for a populated directory, 3.5.1 prints
                        // delete.c:260-263 "cannot delete non-empty directory" and
                        // delete.c:384-397 "could not make way for new regular
                        // file", then hangs (measured). oc reports the same two
                        // lines and skips the follower, ending the run with 23.
                        #[cfg(unix)]
                        let cleared = self.make_way_for_replacement(
                            writer,
                            &link_path,
                            relative_path,
                            dest_dir,
                            sandbox,
                            MakeWayFor::File,
                        );
                        #[cfg(not(unix))]
                        let cleared = self.make_way_for_replacement(
                            writer,
                            &link_path,
                            relative_path,
                            dest_dir,
                            MakeWayFor::File,
                        );
                        if cleared.is_err() {
                            continue;
                        }
                    }

                    // Ensure parent directory exists.
                    if let Some(parent) = link_path.parent() {
                        #[cfg(unix)]
                        let _ = super::dest_create_dir_all(sandbox, dest_dir, parent);
                        #[cfg(not(unix))]
                        let _ = fs::create_dir_all(parent);
                    }
                }

                // upstream: hlink.c:maybe_hard_link() -> atomic_create() -> do_link()
                //
                // On Unix, when the sandbox is plumbed and the
                // follower's destination parent is the sandbox root,
                // route through `linkat(AT_FDCWD, leader, dirfd, leaf,
                // 0)` so a mid-syscall symlink swap on the follower's
                // parent cannot redirect the create to an
                // attacker-chosen directory. Falls back to
                // `fast_io::hard_link` (direct `linkat(2)` syscall) for
                // the multi-component and no-sandbox cases, preserving
                // the existing
                // `EXDEV` / `EPERM` error semantics. Windows stays on
                // the path-based fallback.
                #[cfg(unix)]
                let link_result = if linked_at_once.is_some() {
                    Ok(())
                } else {
                    fast_io::linkat_via_sandbox_or_fallback(
                        sandbox,
                        &leader_path,
                        dest_dir,
                        relative_path,
                        &link_path,
                    )
                };
                #[cfg(not(unix))]
                let link_result = if linked_at_once.is_some() {
                    Ok(())
                } else {
                    fast_io::hard_link(&leader_path, &link_path)
                };
                if let Err(e) = link_result {
                    // upstream: hlink.c:492-502 hard_link_one() -
                    // rsyserr(FERROR_XFER, errno, "link %s => %s failed",
                    // full_fname(fname), oldname) whatever the errno, then on
                    // to the next file. FERROR_XFER lifts the exit to
                    // RERR_PARTIAL (23); no errno aborts the transfer.
                    let _ = self.emit_generator_error_xfer(
                        writer,
                        &format!(
                            "link {} => {} failed",
                            self.full_fname_in_dest(dest_dir, &link_path),
                            leader_path
                                .strip_prefix(dest_dir)
                                .unwrap_or(&leader_path)
                                .display()
                        ),
                        &e,
                    );
                    // upstream 3.5.2: hlink.c:478-488,581-595 (RsyncProject/rsync#741) -
                    // on EMLINK/EXDEV, fall back to materializing a regular file from
                    // the leader and re-root the group so later members link to it.
                    #[cfg(unix)]
                    let can_fallback_copy = entry.is_file()
                        && matches!(
                            e.raw_os_error(),
                            Some(fast_io::errno::EMLINK | fast_io::errno::EXDEV)
                        );
                    #[cfg(not(unix))]
                    let can_fallback_copy = false;
                    if can_fallback_copy && std::fs::copy(&leader_path, &link_path).is_ok() {
                        if let Ok(meta) = std::fs::metadata(&leader_path) {
                            let _ = std::fs::set_permissions(&link_path, meta.permissions());
                            if let Ok(mtime) = meta.modified() {
                                let _ = fast_io::set_path_times(
                                    &link_path,
                                    None,
                                    Some(filetime::FileTime::from_system_time(mtime)),
                                    true,
                                );
                            }
                        }
                        tracker.reroot_leader(leader_idx, link_path.clone());
                        let iflags =
                            ItemFlags::from_raw(ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_IS_NEW);
                        let _ =
                            self.emit_itemize_indexed(writer, follower_ndx, &iflags, entry, None);
                    }
                    continue;
                }
                // upstream: hlink.c:finish_hard_link() - itemize new hardlink.
                // The xname is the leader's transfer-relative name so the row
                // renders the `%L` ` => <leader>` suffix (hlink.c:245-248 pass
                // `realname`; log.c:956-959 render ` => hlink`).
                let iflags = ItemFlags::from_raw(
                    ItemFlags::ITEM_LOCAL_CHANGE
                        | ItemFlags::ITEM_XNAME_FOLLOWS
                        | ItemFlags::ITEM_IS_NEW,
                );
                let leader_rel = leader_path.strip_prefix(dest_dir).unwrap_or(&leader_path);
                let xname = leader_rel.display().to_string();
                let _ = self.emit_itemize_indexed(
                    writer,
                    follower_ndx,
                    &iflags,
                    entry,
                    Some(xname.as_bytes()),
                );
                // upstream: hlink.c:249-250 - "%s => %s" at INFO_GTE(NAME, 1)
                // when a hardlink follower is linked to its leader.
                info_log!(
                    Name,
                    1,
                    "{} => {}",
                    relative_path.display(),
                    self.shown(&leader_path).display()
                );
            }

            self.hardlink_tracker = Some(tracker);
        }

        // Protocol 28-29 hardlinks are normalized to hardlink_idx/hlink_first
        // during file list reception (normalize_pre30_hardlinks), so the
        // protocol 30+ path above handles both versions uniformly.
        Ok(())
    }
}

/// Sanitizes a received symlink target so it cannot resolve above the module
/// root, for daemon modules that disabled `munge symlinks`.
///
/// Mirrors upstream `flist.c:1576`, which applies `sanitize_path(...,
/// SP_DEFAULT)` to the target whenever `sanitize_paths && !munge_symlinks`.
/// `sanitize_paths` is set for a daemon module whose path survives the chroot
/// (`clientserver.c:1107-1108`); a module chrooted to its own root relies on the
/// chroot instead and stores the target verbatim, as does the client end of a
/// daemon connection (measured against rsync 3.5.2).
///
/// This rewrite is what makes an absolute target relative, so a link to
/// `/etc/hostname` becomes the in-tree `etc/hostname` and `--safe-links` no
/// longer treats it as escaping. That is upstream's behaviour, measured against
/// rsync 3.4.4 and 3.5.0 as daemon receivers under `use chroot = false` plus
/// `munge symlinks = false`: both create the link with the rewritten target.
///
/// Byte-level like the munge sibling above: a symlink target is a raw byte
/// string on the wire, and decoding it through `String` would rewrite the very
/// value being made safe.
///
/// `entry_path` is the entry's own relative path; its parent supplies the
/// depth budget upstream passes as `lastdir_depth`, so a target that walks back
/// no further than the transfer root survives intact.
#[cfg(unix)]
fn sanitize_received_symlink_target(target: &Path, entry_path: &Path) -> std::path::PathBuf {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let sanitized = crate::sanitize_path::sanitize_path_bytes_default(
        target.as_os_str().as_bytes(),
        containing_dir_depth(entry_path),
    );
    std::path::PathBuf::from(OsString::from_vec(sanitized))
}

/// Number of directory levels the entry sits below the transfer root.
///
/// Mirrors upstream `util1.c:1234 count_dir_elements()` applied to `lastdir`,
/// the entry's own directory (`flist.c:1113`). `count_dir_elements` skips `.`
/// elements, which is what filtering to `Component::Normal` reproduces; the
/// received name is already sanitized by this point, so no `..` remains for the
/// two to disagree about.
#[cfg(unix)]
fn containing_dir_depth(entry_path: &Path) -> usize {
    entry_path.parent().map_or(0, |parent| {
        parent
            .components()
            .filter(|component| matches!(component, std::path::Component::Normal(_)))
            .count()
    })
}

/// Prepends the `/rsyncd-munged/` prefix to a symlink target.
///
/// Mirrors upstream `flist.c:1544-1547` where the receiver prepends
/// `SYMLINK_PREFIX` to the wire target so the on-disk symlink cannot resolve
/// outside the module root when followed. Only invoked when the daemon module
/// has `munge symlinks = yes` (or the `!use_chroot` auto default).
///
/// The transform is a pure byte-level prepend so a non-UTF-8 target still
/// receives the ASCII prefix without any lossy decode. The matching strip
/// happens on the sender via `strip_symlink_munge_prefix` in
/// `crate::generator::file_list::entry`.
#[cfg(unix)]
pub(in crate::receiver) fn apply_symlink_munge_prefix(target: &Path) -> std::path::PathBuf {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let mut bytes = ::metadata::SYMLINK_MUNGE_PREFIX.as_bytes().to_vec();
    bytes.extend_from_slice(target.as_os_str().as_bytes());
    std::path::PathBuf::from(OsString::from_vec(bytes))
}

/// Creates a symbolic link at `link_path` pointing to `target` on Windows.
///
/// Resolves `target` against the link's parent directory to decide whether the
/// link refers to a directory: a directory link goes through
/// [`fast_io::create_directory_symlink_or_junction`] (real symlink, falling
/// back to a junction on a privilege refusal), while a file link uses
/// [`fast_io::create_file_symlink`], which surfaces `ERROR_PRIVILEGE_NOT_HELD`
/// so the caller can skip the entry. A target that does not resolve to an
/// existing directory (including a dangling link) is treated as a file link.
///
/// Mirrors the local-copy executor's `create_symlink`, which distinguishes
/// directory from file links via the source's metadata.
#[cfg(windows)]
fn create_windows_symlink(target: &Path, link_path: &Path) -> std::io::Result<()> {
    let resolved = match link_path.parent() {
        Some(parent) => parent.join(target),
        None => target.to_path_buf(),
    };
    let resolved = fast_io::literal_path(&resolved)?;
    let is_dir = matches!(fs::metadata(&resolved), Ok(meta) if meta.file_type().is_dir());
    if is_dir {
        fast_io::create_directory_symlink_or_junction(target, link_path).map(|_| ())
    } else {
        fast_io::create_file_symlink(target, link_path)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    /// A follower whose name is free beside a recorded leader is linked at
    /// once; every other case declines and changes nothing, so the checked
    /// path still decides those exactly as it did. That split is what lets
    /// the usual follower skip the leader stat and the parent lookup.
    #[cfg(unix)]
    #[test]
    fn link_to_recorded_leader_takes_only_the_case_that_needs_no_checks() {
        use std::os::unix::fs::MetadataExt;
        use std::path::Path;

        use crate::receiver::ReceiverContext;

        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path();
        fs::create_dir(dest.join("d")).unwrap();
        fs::write(dest.join("d/leader"), b"x").unwrap();
        let sandbox = fast_io::DirSandbox::open_root(dest).unwrap();
        let mut tracker = engine::HardlinkApplyTracker::new();
        let _ = tracker.record_leader(7, dest.join("d/leader"));
        let _ = tracker.record_leader(9, dest.join("d/gone"));
        let try_link = |gnum: u32, rel: &str| {
            ReceiverContext::link_to_recorded_leader(
                &tracker,
                gnum,
                dest,
                Some(&sandbox),
                Path::new(rel),
                &dest.join(rel),
                false,
            )
        };
        let leader_ino = fs::metadata(dest.join("d/leader")).unwrap().ino();

        for free in ["d/new", "top"] {
            assert_eq!(try_link(7, free), Some(dest.join("d/leader")), "{free}");
            assert_eq!(
                fs::metadata(dest.join(free)).unwrap().ino(),
                leader_ino,
                "{free} is the leader's inode"
            );
        }

        fs::write(dest.join("d/taken"), b"other").unwrap();
        assert_eq!(try_link(7, "d/taken"), None, "an existing name is left");
        assert_eq!(fs::read(dest.join("d/taken")).unwrap(), b"other");

        std::os::unix::fs::symlink("nowhere", dest.join("d/dangling")).unwrap();
        assert_eq!(
            try_link(7, "d/dangling"),
            None,
            "a dangling symlink is a name"
        );
        assert!(
            fs::symlink_metadata(dest.join("d/dangling"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        assert_eq!(try_link(7, "d/leader"), None, "the leader itself");
        assert_eq!(try_link(8, "d/unrecorded"), None, "no recorded leader");
        assert_eq!(try_link(9, "d/orphan"), None, "the recorded leader is gone");
        assert_eq!(try_link(7, "absent/x"), None, "the parent is missing");

        // A name the itemize pass saw missing is linked without a stat, and
        // one that turned up since is refused by the link itself.
        let link_known_free = |rel: &str| {
            ReceiverContext::link_to_recorded_leader(
                &tracker,
                7,
                dest,
                Some(&sandbox),
                Path::new(rel),
                &dest.join(rel),
                true,
            )
        };
        assert_eq!(link_known_free("d/known"), Some(dest.join("d/leader")));
        assert_eq!(
            fs::metadata(dest.join("d/known")).unwrap().ino(),
            leader_ino
        );
        assert_eq!(
            link_known_free("d/taken"),
            None,
            "the link refuses a taken name"
        );
        assert_eq!(fs::read(dest.join("d/taken")).unwrap(), b"other");

        for untouched in ["d/unrecorded", "d/orphan", "absent"] {
            assert!(
                fs::symlink_metadata(dest.join(untouched)).is_err(),
                "{untouched} must not be created"
            );
        }
    }

    /// The receiver honours `-J`/`--omit-link-times`: a received symlink's mtime
    /// is preserved only when `--times` is set AND `--omit-link-times` is not.
    ///
    /// This is the transfer-side honoring decision fed to every
    /// `apply_symlink_metadata_from_entry` call in `create_symlinks`. It mirrors
    /// the local copy executor, which builds symlink options as
    /// `metadata_options.clone().preserve_times(false)` when
    /// `omit_link_times_enabled()`.
    ///
    /// upstream: rsync.c:745-747 - `set_file_attrs()` adds `ATTRS_SKIP_MTIME` for a
    /// symlink when `omit_link_times`. options.c:3378-3379 packs the compact 'J'
    /// only on a push (`am_sender`), so on a pull the receiver applies it itself.
    #[cfg(any(unix, windows))]
    #[test]
    fn omit_link_times_controls_symlink_mtime_preservation() {
        use std::ffi::OsString;

        use protocol::ProtocolVersion;

        use crate::config::ServerConfig;
        use crate::flags::ParsedServerFlags;
        use crate::handshake::HandshakeResult;
        use crate::receiver::ReceiverContext;
        use crate::role::ServerRole;

        let handshake = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let make = |times: bool, omit: bool| ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-r".to_owned(),
            flags: ParsedServerFlags {
                times,
                omit_link_times: omit,
                recursive: true,
                ..ParsedServerFlags::default()
            },
            args: vec![OsString::from(".")],
            ..Default::default()
        };

        let ctx = ReceiverContext::new_for_test(&handshake, make(true, false));
        assert!(
            ctx.preserve_symlink_times(),
            "-t without -J must preserve the symlink mtime"
        );

        let ctx = ReceiverContext::new_for_test(&handshake, make(true, true));
        assert!(
            !ctx.preserve_symlink_times(),
            "-J must suppress the symlink mtime even under -t"
        );

        let ctx = ReceiverContext::new_for_test(&handshake, make(false, false));
        assert!(
            !ctx.preserve_symlink_times(),
            "without -t there is no source mtime to preserve"
        );
    }

    /// A symlink whose only difference from the sender is its mtime still
    /// itemizes: upstream's up-to-date branch calls `itemize(fname, file, ndx,
    /// 0, &sx, 0, 0, NULL)` (`generator.c:2405-2409`), and inside `itemize()`
    /// `keep_time` is true for a symlink under `-t` without `-J`
    /// (`generator.c:600-603`), so `mtime_differs()` lights `ITEM_REPORT_TIME`
    /// (`generator.c:615-619`) and the row renders `.L..t......`. `--omit-link-times`
    /// and a run without `--times` both drop `keep_time`, suppressing the row.
    #[cfg(unix)]
    #[test]
    fn mtime_only_symlink_change_itemizes_dot_l_dot_t() {
        use std::ffi::OsString;
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;

        use protocol::ProtocolVersion;
        use protocol::flist::FileEntry;

        use crate::config::ServerConfig;
        use crate::flags::ParsedServerFlags;
        use crate::generator::ItemFlags;
        use crate::generator::itemize::{ItemizeContext, format_iflags};
        use crate::handshake::HandshakeResult;
        use crate::receiver::ReceiverContext;
        use crate::role::ServerRole;

        let handshake = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let config = |times: bool, omit: bool| ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-r".to_owned(),
            flags: ParsedServerFlags {
                times,
                omit_link_times: omit,
                recursive: true,
                ..ParsedServerFlags::default()
            },
            args: vec![OsString::from(".")],
            ..Default::default()
        };

        let dir = tempfile::tempdir().unwrap();
        let link_path = dir.path().join("link");
        symlink("target", &link_path).unwrap();

        // Sender's view: same target, but an mtime far from the freshly created
        // on-disk link (which carries ~now). Same target routes through the
        // up-to-date branch; the differing mtime is the only change.
        let mut entry =
            FileEntry::new_symlink(PathBuf::from("link"), 0o777, PathBuf::from("target"));
        entry.set_mtime(1_000_000_000, 0);

        // -t without -J: keep_time is true, so the mtime difference lights `t`.
        let ctx = ReceiverContext::new_for_test(&handshake, config(true, false));
        let raw = ctx.existing_symlink_iflags(
            &entry,
            &link_path,
            std::fs::symlink_metadata(&link_path)
                .ok()
                .map(fast_io::EntryMetadata::from)
                .as_ref(),
        );
        assert_ne!(
            raw & ItemFlags::ITEM_REPORT_TIME,
            0,
            "an mtime-only symlink change must set ITEM_REPORT_TIME"
        );
        let row = format_iflags(
            &ItemFlags::from_raw(raw),
            &entry,
            false,
            &ItemizeContext::default(),
        );
        assert_eq!(
            row, ".L..t......",
            "upstream itemizes an mtime-only symlink change as .L..t......"
        );

        // -J drops the symlink mtime leg, so no significant flag survives.
        let ctx = ReceiverContext::new_for_test(&handshake, config(true, true));
        assert_eq!(
            ctx.existing_symlink_iflags(
                &entry,
                &link_path,
                std::fs::symlink_metadata(&link_path)
                    .ok()
                    .map(fast_io::EntryMetadata::from)
                    .as_ref(),
            ) & ItemFlags::SIGNIFICANT_ITEM_FLAGS,
            0,
            "--omit-link-times must suppress the mtime-only symlink row"
        );

        // Without -t there is no mtime comparison at all.
        let ctx = ReceiverContext::new_for_test(&handshake, config(false, false));
        assert_eq!(
            ctx.existing_symlink_iflags(
                &entry,
                &link_path,
                std::fs::symlink_metadata(&link_path)
                    .ok()
                    .map(fast_io::EntryMetadata::from)
                    .as_ref(),
            ) & ItemFlags::SIGNIFICANT_ITEM_FLAGS,
            0,
            "without --times there is no mtime comparison for the symlink"
        );
    }

    /// Verifies `fast_io::hard_link` creates a valid hard link regardless of
    /// whether io_uring handles it or `std::fs::hard_link` does.
    #[test]
    fn hard_link_via_io_uring_or_fallback_creates_link() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("link_src.txt");
        let dst = dir.path().join("link_dst.txt");

        fs::write(&src, b"hardlink payload").unwrap();

        fast_io::hard_link(&src, &dst).unwrap();

        assert!(src.exists());
        assert!(dst.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"hardlink payload");

        // Verify they share the same inode (both point to same data).
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let src_meta = fs::metadata(&src).unwrap();
            let dst_meta = fs::metadata(&dst).unwrap();
            assert_eq!(src_meta.ino(), dst_meta.ino());
        }
    }

    /// Verifies that attempting to hard link to an existing destination fails
    /// with an appropriate error (io_uring or fallback path).
    #[test]
    fn hard_link_via_io_uring_or_fallback_fails_when_dst_exists() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("link_src_exists.txt");
        let dst = dir.path().join("link_dst_exists.txt");

        fs::write(&src, b"source").unwrap();
        fs::write(&dst, b"existing").unwrap();

        let result = fast_io::hard_link(&src, &dst);
        assert!(result.is_err());
    }

    /// Verifies the hardlink `%s => %s` and `%s is uptodate` emission shapes
    /// match upstream rsync byte-for-byte.
    ///
    /// upstream: log.c log_item / send_directory NAME emissions
    /// upstream: hlink.c:237-238 (`"is uptodate"`) and hlink.c:249-250 (`"=>"`).
    #[test]
    fn hardlink_name_level_emission_shape_matches_upstream() {
        use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, info_log, init};

        let mut cfg = VerbosityConfig::default();
        cfg.info.name = 2;
        init(cfg);
        let _ = drain_events();

        let follower = std::path::Path::new("dir/follower");
        let leader = std::path::Path::new("dir/leader");
        info_log!(Name, 1, "{} => {}", follower.display(), leader.display());
        info_log!(Name, 2, "{} is uptodate", follower.display());

        let messages: Vec<String> = drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Info {
                    flag: InfoFlag::Name,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect();

        assert!(
            messages.iter().any(|m| m == "dir/follower => dir/leader"),
            "missing upstream hardlink => emission: {messages:?}"
        );
        assert!(
            messages.iter().any(|m| m == "dir/follower is uptodate"),
            "missing upstream `is uptodate` emission: {messages:?}"
        );
    }

    /// Verifies NAME emissions are suppressed when the flag level is below
    /// the emission level.
    #[test]
    fn hardlink_name_emissions_suppressed_at_level_zero() {
        use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, info_log, init};

        let cfg = VerbosityConfig::default();
        init(cfg);
        let _ = drain_events();

        info_log!(Name, 1, "src => dst");
        info_log!(Name, 2, "src is uptodate");

        let messages: Vec<_> = drain_events()
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    DiagnosticEvent::Info {
                        flag: InfoFlag::Name,
                        ..
                    }
                )
            })
            .collect();

        assert!(
            messages.is_empty(),
            "NAME emissions must be gated by InfoFlag::Name level: {messages:?}"
        );
    }

    /// Verifies the receiver-side `--debug=HLINK` follower emission shape
    /// matches upstream `hlink.c:hard_link_check()` byte-for-byte.
    ///
    /// upstream: hlink.c:320-401 hard_link_check() DEBUG_GTE(HLINK, 2) emissions
    #[test]
    fn hardlink_debug_hlink_leader_emission_matches_upstream() {
        use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};
        use protocol::flist::{trace_leader_is, trace_looking_for_leader, trace_virtual_first};

        let mut cfg = VerbosityConfig::default();
        cfg.debug.hlink = 2;
        init(cfg);
        let _ = drain_events();

        trace_looking_for_leader(4, "dir/follower", 1);
        trace_leader_is(4, "dir/follower", 1, 1, "dest/leader");
        trace_virtual_first(5, "dir/orphan", 2);

        let msgs: Vec<String> = drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug {
                    flag: DebugFlag::Hlink,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect();

        assert!(
            msgs.iter()
                .any(|m| m == "hlink for 4 (dir/follower,1): looking for a leader")
        );
        assert!(
            msgs.iter()
                .any(|m| m == "hlink for 4 (dir/follower,1): leader is 1 (dest/leader)")
        );
        assert!(
            msgs.iter()
                .any(|m| m == "hlink for 5 (dir/orphan,2): virtual first")
        );
    }
}
