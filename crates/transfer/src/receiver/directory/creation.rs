//! Directory creation logic - batch and incremental modes.
//!
//! Handles `create_directories` (parallel metadata application),
//! `ensure_relative_parents` (for `--relative` paths),
//! `create_directory_incremental` (single-directory creation during
//! incremental recursion), and `touch_up_dirs` (mtime repair after
//! file writes clobber directory timestamps).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::disk_commit::LiveAclCache;
use logging::{debug_log, info_log};
use metadata::{AclIdMapper, MetadataOptions, apply_metadata_with_pre_transfer_stat};
use protocol::flist::FileEntry;
use protocol::xattr::XattrList;

use super::FailedDirectories;
use super::obstacle::MakeWayFor;
use engine::existence_gate::ExistenceSkip;

/// Why the parallel directory-metadata phase could not finish one directory.
enum DirApplyFailure {
    /// A `set_file_attrs()` step failed; reported as upstream's `FERROR_XFER`.
    Attrs(metadata::MetadataError),
    /// An ACL or xattr apply failed; collected with the other soft errors.
    Other(PathBuf, String),
}
use crate::receiver::{ReceiverContext, apply_acls_from_receiver_cache};

/// Whether a directory's xattr list is applied by its own attribute pass.
///
/// upstream: generator.c:2331 hands `set_file_attrs()` a NULL fnamecmp, so
/// rsync.c:739 skips `set_xattr()` there. A directory gets its list only
/// when `itemize()` reported `ITEM_REPORT_XATTR` (generator.c:655-666): a new
/// directory carrying xattrs, or one whose xattrs differ from the sender's.
/// An up-to-date directory keeps its xattrs and its ctime.
const fn dir_xattrs_reported(iflags: u32) -> bool {
    iflags & crate::generator::ItemFlags::ITEM_REPORT_XATTR != 0
}

/// Outcome of classifying a directory destination before creation.
///
/// Mirrors upstream's generator dir preparation: `gen_entry_stat(fname, file,
/// &sx.st, keep_dirlinks && is_dir)` (`generator.c:2153`) classifies the
/// destination, then a non-directory destination is deleted via
/// `delete_item(..., del_opts | DEL_FOR_DIR)` before the mkdir
/// (`generator.c:2275-2279`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirDestination {
    /// Destination is absent - create it (and honour `--existing` skipping).
    Missing,
    /// Destination already usable as a directory - reuse it. Either a real
    /// directory, or a symlink-to-directory followed under `--keep-dirlinks`.
    Existing,
    /// A non-directory stood in the way and was cleared - create a real
    /// directory in its place. The destination existed, so `--existing` does
    /// NOT skip it.
    ReplacedNonDirectory,
}

impl DirDestination {
    /// Whether a directory must be materialised (mkdir) for this outcome.
    const fn needs_mkdir(self) -> bool {
        matches!(self, Self::Missing | Self::ReplacedNonDirectory)
    }
}

/// A directory's pre-transfer `stat`, which `dest_mode()` reads as its
/// `exists` and current bits (upstream: generator.c:2292).
///
/// On Unix it is taken through the destination sandbox, upstream's
/// `do_stat_at()`.
fn pre_transfer_stat(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    dir_path: &Path,
) -> Option<fast_io::EntryMetadata> {
    #[cfg(unix)]
    return super::dest_lstat(sandbox, dest_dir, dir_path, true).ok();
    #[cfg(not(unix))]
    {
        let _ = dest_dir;
        fs::metadata(dir_path)
            .ok()
            .map(fast_io::EntryMetadata::from)
    }
}

/// Reports whether a directory whose final permission bits are `real_mode`
/// must be granted a temporary `u+rwx` while the receiver writes files into
/// it, with the real mode restored afterward by `touch_up_dirs`.
///
/// Mirrors upstream `generator.c:2341-2350`: when the receiver is not root,
/// is not running `--fake-super`, and the target directory mode lacks full
/// user `rwx` (`(mode & S_IRWXU) != S_IRWXU`), the generator chmods the
/// directory to `mode | S_IRWXU` so `mkstemp()` can create temp files inside
/// it, then sets `need_retouch_dir_perms` so the restrictive mode is
/// reinstated at the end of the transfer (`generator.c:3084`,
/// `fix_dir_perms`). Without this, a source directory with a read-only mode
/// (for example `0555`) leaves the destination directory unwritable and every
/// file transfer into it fails with `mkstemp ... Permission denied`.
///
/// This is a separate chmod after the attributes are set, as upstream's is, so
/// a refusal gets its own line (`raise_dir_for_transfer`). Without `--perms`
/// the apply itself also raises (`metadata::apply_permissions_from_entry`), and
/// its restore is recorded via [`ReceiverContext::record_dir_perm_restore`].
#[cfg(unix)]
fn dir_needs_writable_transfer_mode(fake_super: bool, real_mode: u32) -> bool {
    !fake_super
        && !metadata::am_root()
        // upstream: generator.c:2341 - (file->mode & S_IRWXU) != S_IRWXU
        && (real_mode & 0o700) != 0o700
}

/// The permission bits of a directory whose raise has to be checked: the
/// entry's with `--perms`, and without it the ones an existing directory keeps
/// (rsync.c:475-485 `dest_mode()`). `None` for a directory this run makes
/// without `--perms`: it is our own, so the raise in the apply is not refused.
/// `None` without `--perms` under `--super` too: that sets `am_root`, so
/// upstream tries no chmod that could be refused (generator.c:2341).
#[cfg(unix)]
fn raise_base_mode(
    options: &MetadataOptions,
    entry: &FileEntry,
    pre_transfer: Option<&fast_io::EntryMetadata>,
) -> Option<u32> {
    if options.permissions() {
        Some(entry.permissions())
    } else if options.am_root() {
        None
    } else {
        pre_transfer.map(|existing| existing.mode() & 0o7777)
    }
}

impl ReceiverContext {
    /// Records the strict `dest_mode()` permission bits `touch_up_dirs` must
    /// reinstate on a `!preserve_perms` directory that the metadata apply
    /// raises to owner-`rwx` for the transfer.
    ///
    /// Upstream rewrites `file->mode = dest_mode(...)` in place
    /// (generator.c:2292), so its `touch_up_dirs` reads the collapsed mode
    /// straight off the flist. oc's flist keeps the sender's original mode, and
    /// for a pre-existing directory the collapsed mode (the destination's own
    /// pre-transfer bits, rsync.c:475-485) is only recoverable now - after the
    /// raise the on-disk owner bits are gone - so it is recorded at first-visit
    /// time. The restore condition mirrors `fix_dir_perms = !am_root &&
    /// !(file->mode & S_IWUSR)` (generator.c:3084); the raise condition mirrors
    /// `(file->mode & S_IRWXU) != S_IRWXU` (generator.c:2341).
    ///
    /// The `--perms` arm does not record: its restore keeps reading the flist
    /// entry directly in [`Self::touch_up_dirs`].
    #[cfg(unix)]
    fn record_dir_perm_restore(
        &self,
        dir_path: &Path,
        entry: &FileEntry,
        metadata_opts: &MetadataOptions,
        pre_transfer: Option<&fast_io::EntryMetadata>,
    ) {
        if metadata_opts.permissions() || metadata_opts.fake_super_enabled() || metadata::am_root()
        {
            return;
        }
        let target = metadata::directory_dest_mode(
            dir_path,
            entry.permissions(),
            metadata_opts,
            pre_transfer,
        );
        if target & 0o700 != 0o700 && target & 0o200 == 0 {
            self.dir_perm_restores
                .lock()
                .expect("dir_perm_restores poisoned")
                .push((dir_path.to_path_buf(), target));
        }
    }

    /// Classifies a directory destination, clearing a non-directory out of the
    /// way first when required.
    ///
    /// A `.exists()`-style probe would be wrong here: it follows symlinks, so a
    /// destination symlink-to-directory would always be treated as an existing
    /// directory and never replaced, diverging from upstream when
    /// `--keep-dirlinks` is off. Treating every non-symlink as a directory is
    /// wrong the other way: a regular file, FIFO, socket or device would then
    /// receive the directory's attributes and every entry below it would fail
    /// `ENOTDIR`.
    ///
    /// The removal goes through [`ReceiverContext::make_way_for_replacement`],
    /// the receiver's one `delete_item()` counterpart, so the obstacle is backed
    /// up under `--backup`, the unlink is confined to the destination, and a
    /// refusal is reported in upstream's words before the `Err` comes back.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2153` - `gen_entry_stat(fname, file, &sx.st, keep_dirlinks && is_dir)`
    /// - `generator.c:2275-2279` - `statret == 0 && stype != FT_DIR` reaches
    ///   `delete_item(fname, sx.st.st_mode, del_opts | DEL_FOR_DIR)`, then `statret = -1`
    /// - `delete.c:323-347` - the non-directory arm: `make_backup()` or `unlink`
    fn classify_dir_destination<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        dir_path: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        dest_dir: &Path,
        relative_path: &Path,
    ) -> io::Result<DirDestination> {
        // `writer`, `dest_dir` and `relative_path` serve the obstacle removal,
        // which has a confined arm on Unix and a reporting arm on Windows.
        #[cfg(not(any(unix, windows)))]
        let _ = (&writer, dest_dir, relative_path);
        // upstream: generator.c:2153 gen_entry_stat() - do_lstat_at() against
        // the pinned destination, so a parent swapped after entry is not walked.
        #[cfg(unix)]
        let probe = super::dest_lstat(sandbox, dest_dir, dir_path, false)
            .map(|m| (m.is_dir(), m.is_symlink()));
        #[cfg(not(unix))]
        let probe = fs::symlink_metadata(dir_path).map(|m| (m.is_dir(), m.is_symlink()));
        match probe {
            Ok((true, _)) => Ok(DirDestination::Existing),
            Ok((false, is_symlink)) => {
                if is_symlink && self.config.flags.keep_dirlinks {
                    #[cfg(unix)]
                    let resolves_to_dir = super::dest_lstat(sandbox, dest_dir, dir_path, true)
                        .is_ok_and(|m| m.is_dir());
                    #[cfg(not(unix))]
                    let resolves_to_dir = fs::metadata(dir_path).is_ok_and(|meta| meta.is_dir());
                    if resolves_to_dir {
                        // upstream: generator.c:2153 - keep_dirlinks follows the
                        // destination symlink-to-directory instead of replacing it.
                        return Ok(DirDestination::Existing);
                    }
                }
                // upstream: generator.c:2275-2279 - anything that is not a
                // directory is handed to delete_item(fname, sx.st.st_mode,
                // del_opts | DEL_FOR_DIR) before the mkdir. syscall.c makes the
                // unlink a no-op under dry_run, which still leaves statret at
                // -1, so a dry run classifies the same way without removing.
                if !self.config.flags.skip_dest_writes() {
                    #[cfg(unix)]
                    self.make_way_for_replacement(
                        writer,
                        dir_path,
                        relative_path,
                        dest_dir,
                        sandbox,
                        MakeWayFor::Directory,
                    )?;
                    #[cfg(windows)]
                    self.make_way_for_replacement(
                        writer,
                        dir_path,
                        relative_path,
                        dest_dir,
                        MakeWayFor::Directory,
                    )?;
                    #[cfg(not(any(unix, windows)))]
                    fs::remove_file(dir_path)?;
                }
                Ok(DirDestination::ReplacedNonDirectory)
            }
            // A stat failure of ANY errno class classifies as `Missing`; it is
            // never raised from here.
            //
            // upstream: generator.c:2153-2154 - `statret = gen_entry_stat(...);
            // stat_errno = errno;`. Every later branch tests `statret`, not the
            // errno class, and `generator.c:2275` gates the obstruction removal
            // on `statret == 0`. A stat that failed therefore never reaches
            // `delete_item()`: it falls through to `gen_entry_mkdir()`
            // (`generator.c:2268`/`1873`), and that mkdir's error is the one
            // reported. `stat_errno` is consulted only by the `--existing`
            // ENOENT test at generator.c:2172.
            //
            // Consequently the ONLY `Err` this function may return is the
            // refused removal above - upstream's `goto skipping_dir_contents`
            // (`generator.c:2277-2278`), which the caller treats as a hard
            // failure that skips the directory and its contents. Raising the
            // stat error here instead would route ENOTDIR - the "a plain file
            // sits where a parent directory should be" shape - into that same
            // skip arm, laundering a hard mkdir failure into `Ok(None)` and
            // hiding it from the caller's exit-code path.
            Err(_) => Ok(DirDestination::Missing),
        }
    }

    /// Whether the module's daemon filter refuses the directory `entry`,
    /// reporting the refusal the way `recv_generator()` does.
    ///
    /// # Errors
    ///
    /// As [`DaemonFilterGate::allows`](crate::receiver::DaemonFilterGate::allows).
    fn daemon_refuses_dir<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        filters: Option<&mut crate::receiver::DaemonFilterGate>,
        writer: &mut W,
        entry: &FileEntry,
    ) -> io::Result<bool> {
        let Some(filters) = filters else {
            return Ok(false);
        };
        // upstream: generator.c:2040 check_filter() sees the raw name bytes,
        // so the gate is probed with the path itself.
        let name = entry.path();
        if name.as_os_str() == "." || name.as_os_str().is_empty() {
            return Ok(false);
        }
        // upstream: generator.c:2026-2036 - a directory below an
        // already-refused one is dropped in silence; only the outermost
        // refusal is reported.
        if filters.refuses_ancestor(name)? {
            return Ok(true);
        }
        if filters.allows(name, true)? {
            return Ok(false);
        }
        let _ = self.emit_error_xfer_line(
            writer,
            Self::daemon_refusal_line("directory", &entry.name_bytes()),
        );
        // upstream: generator.c:2051-2052 jumps to `skipping_dir_contents`,
        // whose FERROR notice (generator.c:2319) announces that the
        // directory's contents are being dropped.
        let _ = self.emit_error_line(
            writer,
            "*** Skipping any contents from this failed directory ***\n",
        );
        Ok(true)
    }

    /// Creates directories from the file list, applying metadata in parallel.
    ///
    /// Two-phase approach: directory creation is sequential (cheap, respects
    /// parent-child ordering), metadata application (`chown`/`chmod`/`utimes`)
    /// is dispatched through `crate::parallel_io::map_blocking`, which runs on
    /// rayon's work-stealing pool when the directory count exceeds the
    /// `ParallelOp::Metadata` threshold and falls back to sequential iteration
    /// below it.
    ///
    /// Returns a list of metadata errors encountered (path, error message).
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:754` - `dry_run` skips all filesystem modifications
    /// - `generator.c:2274-2350` - directory creation and metadata in `recv_generator()`
    /// - `generator.c:2305-2308` - `itemize()` is invoked once per directory entry,
    ///   so a freshly mkdir'd dir emits `cd+++++++++ <name>/` and an existing one
    ///   emits a metadata-only `.d ...` row gated by the standard significance check
    pub(in crate::receiver) fn create_directories<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        dest_dir: &Path,
        metadata_opts: &MetadataOptions,
        acl_cache: Option<&LiveAclCache>,
        acl_id_map: Option<&AclIdMapper>,
        failed_dirs: &mut FailedDirectories,
        writer: &mut W,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    ) -> io::Result<Vec<(PathBuf, String)>> {
        // upstream: receiver.c:754 - dry_run skips all filesystem modifications;
        // list-only suppresses the receiver entirely (generator.c:2016).
        if self.config.flags.skip_dest_writes() {
            return Ok(Vec::new());
        }

        // upstream: generator.c:2040-2053 - check_filter(&daemon_filter_list, ...)
        // skips daemon-excluded directories before creation, reporting
        // `ERROR: daemon refused to receive directory "%s"` as FERROR_XFER
        // (generator.c:2047-2052) before the `skipping_dir_contents` jump. A
        // server receiver forwards that frame to the pushing client instead of
        // writing it to the daemon's own stderr.
        let mut daemon_filters = self.daemon_filter_gate(dest_dir)?;
        let dir_entries: Vec<(usize, PathBuf, PathBuf)> = self
            .file_list
            .iter_indexed()
            .filter(|(_, e)| e.is_dir())
            .filter_map(|(idx, e)| {
                self.daemon_refuses_dir(daemon_filters.as_mut(), writer, e)
                    .map(|refused| (!refused).then_some((idx, e)))
                    .transpose()
            })
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            // upstream: generator.c:2238 - an implied parent is skipped after the
            // daemon filter has had its say.
            .filter(|(_, e)| !self.skips_implied_dir(e))
            .map(|(idx, entry)| {
                let relative_path = entry.path().clone();
                let dir_path = if relative_path.as_os_str() == "." {
                    dest_dir.to_path_buf()
                } else {
                    dest_dir.join(&relative_path)
                };
                (idx, relative_path, dir_path)
            })
            .collect();

        // Failed directories with the error text they failed on.
        let mut failed_dir_paths: std::collections::HashMap<PathBuf, String> =
            std::collections::HashMap::new();
        // upstream: generator.c:2165-2176 - directories skipped under
        // --existing (ignore_non_existing) are NOT errors: upstream sets
        // skip_dir / FLAG_MISSING_DIR and never touches io_error. Track them
        // apart from `failed_dir_paths` (real mkdir EACCES failures) so the
        // itemize/metadata passes below skip them without folding a spurious
        // "failed to create directory" into `dir_creation_errors` (which would
        // wrongly set IOERR_GENERAL -> RERR_PARTIAL/exit 23).
        let mut skipped_existing_dirs: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();
        // Track whether each directory was freshly created (true) or already
        // existed (false). Drives the iflags passed to `emit_itemize` so the
        // receiver matches upstream `generator.c:2305-2308`: a new dir emits
        // `cd+++++++++ <name>/`, an existing one emits a metadata-only row
        // gated by the standard significance check.
        let mut dir_was_new: Vec<bool> = Vec::with_capacity(dir_entries.len());
        // upstream: generator.c:2123-2126 - probe each new parent directory's
        // default POSIX ACL when !preserve_perms so dest_mode() folds the bits
        // in. The probe also drives the `DEBUG_GTE(ACL, 1)` emission in
        // `acls.c:1455`. Mirror the gating exactly: only probe when
        // ACLs are preserved and the user did not pass --perms.
        #[cfg(all(
            feature = "acl",
            any(target_os = "linux", target_os = "macos", target_os = "freebsd")
        ))]
        let probe_default_perms = self.config.flags.acls && !self.config.flags.perms;
        #[cfg(all(
            feature = "acl",
            any(target_os = "linux", target_os = "macos", target_os = "freebsd")
        ))]
        let mut probed_parents: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();
        // upstream: generator.c:2305-2308 - itemize() compares a directory
        // against the stat taken when the generator first reaches its flist
        // entry, before any child (which sorts after its parent) is created.
        // The mkdir loop below materialises child subdirectories first, and
        // each child mkdir bumps its parent's on-disk mtime; re-stat'ing an
        // existing directory after the loop would observe that bumped mtime and
        // emit a spurious `.d..t...... ./` for an otherwise-unchanged transfer
        // root. Capture each already-present directory's pre-mkdir stat here so
        // the itemize pass compares against the true pre-transfer state.
        let pre_mkdir_meta: Vec<Option<fast_io::EntryMetadata>> = dir_entries
            .iter()
            .map(|(_, _, dir_path)| {
                pre_transfer_stat(
                    #[cfg(unix)]
                    sandbox,
                    dest_dir,
                    dir_path,
                )
            })
            .collect();
        // upstream: generator.c:2026-2036 - an entry the parent check deferred is
        // decided where the walk reaches it, once the directories above it have
        // been made or skipped.
        let mut orphans = self.orphan_entries.iter().copied().peekable();
        for (pos, (idx, relative_path, dir_path)) in dir_entries.iter().enumerate() {
            while let Some(orphan) = orphans.next_if(|&o| o <= *idx) {
                self.check_deferred_orphan(orphan, failed_dirs)?;
            }
            // `pos` is only read on Unix (the transient owner-rwx raise).
            #[cfg(not(unix))]
            let _ = pos;
            // `relative_path` is only read on Unix (mkdirat fast path).
            #[cfg(not(unix))]
            let _ = relative_path;
            // upstream: generator.c:2026-2036 - everything below a directory
            // that could not be made (`skip_dir`) is dropped in silence; the
            // failure was reported once, for the directory itself.
            if failed_dirs.failed_ancestor(relative_path).is_some() {
                dir_was_new.push(false);
                skipped_existing_dirs.insert(dir_path.clone());
                continue;
            }
            // upstream: generator.c:2165-2220 - the existence gate reads the
            // lstat taken before the symlink obstacle is removed below. A
            // skipped directory goes into the skip set (not `failed_dir_paths`)
            // so the itemize and metadata passes skip it without treating the
            // benign skip as a mkdir failure.
            if let Some(skip) = self.skip_non_regular_by_existence_gate(
                &mut *writer,
                &self.file_list[*idx],
                dest_dir,
                dir_path,
            ) {
                // upstream: generator.c:2164-2177 - a directory `--existing` finds
                // missing becomes `skip_dir`, so everything below it is skipped.
                if skip == ExistenceSkip::NotCreatingNew {
                    failed_dirs.mark_missing(relative_path);
                }
                dir_was_new.push(false);
                skipped_existing_dirs.insert(dir_path.clone());
                continue;
            }
            // upstream: generator.c:2153 / 2276-2279 - classify the destination
            // via lstat (not exists()) so a symlink-to-directory is replaced by
            // a real directory unless --keep-dirlinks is set, in which case it is
            // followed.
            //
            // upstream: generator.c:2276-2279 - a failed
            // `delete_item(..., DEL_FOR_DIR)` does `goto skipping_dir_contents`;
            // it does NOT re-probe and carry on. The previous
            // `.unwrap_or_else(|_| if dir_path.exists() { .. })` recovery was
            // wrong twice over: `exists()` FOLLOWS symlinks, so the very entry
            // whose removal just failed reported as an existing directory, and
            // the transfer then proceeded through a symlink the peer controls.
            // It also swallowed the errno, which is how a denied unlink
            // surfaced three layers later as an opaque EXDEV from the confined
            // walk. upstream generator.c:1783-1807 states the rule for the
            // whole family: a runtime denial is a real failure and is
            // deliberately NOT retried unconfined.
            let dir_dest = match self.classify_dir_destination(
                &mut *writer,
                dir_path,
                #[cfg(unix)]
                sandbox,
                dest_dir,
                relative_path,
            ) {
                Ok(dest) => dest,
                Err(error) => {
                    // upstream: generator.c:2277-2278 - delete_item() has
                    // printed why; `skipping_dir_contents` (generator.c:2323)
                    // adds this notice.
                    let _ = self.emit_error_line(
                        writer,
                        "*** Skipping any contents from this failed directory ***\n",
                    );
                    emit_lsm_audit_hint_once();
                    // Mirrors the mkdir-failure arm below: record the directory
                    // as failed so the itemize and metadata passes skip it and
                    // `dir_creation_errors` folds IOERR_GENERAL into the exit
                    // code, matching upstream's "any errors get reported later".
                    dir_was_new.push(false);
                    failed_dir_paths.insert(dir_path.clone(), error.to_string());
                    failed_dirs.mark_failed(relative_path);
                    continue;
                }
            };
            let is_new = dir_dest.needs_mkdir();
            dir_was_new.push(is_new);
            // upstream: generator.c:2341-2350 - a directory its owner cannot
            // fully use is chmod'ed to `mode | S_IRWXU` when it is visited,
            // ahead of every entry below it, and touch_up_dirs() puts the real
            // mode back. The metadata pass further down applies that raise
            // too, but only once every directory of the list has been made,
            // which is too late for a child of an existing 0555 directory.
            #[cfg(unix)]
            if !is_new
                && !metadata_opts.fake_super_enabled()
                && !metadata::am_root()
                && let Some(existing) = pre_mkdir_meta[pos].as_ref()
                && existing.is_dir()
                && existing.mode() & 0o700 != 0o700
            {
                let _ = super::dest_chmod(
                    sandbox,
                    dest_dir,
                    dir_path,
                    (existing.mode() & 0o7777) | 0o700,
                );
            }
            if is_new {
                #[cfg(all(
                    feature = "acl",
                    any(target_os = "linux", target_os = "macos", target_os = "freebsd")
                ))]
                if probe_default_perms
                    && let Some(parent) = dir_path.parent()
                    && probed_parents.insert(parent.to_path_buf())
                {
                    // upstream: generator.c:2125 dflt_perms = default_perms_for_dir(dn)
                    // Pass umask = 0; upstream prints the ACL-derived bits, not
                    // the umask-derived fallback, so the trace value is umask-independent.
                    let _ = ::metadata::default_perms_for_dir(parent, 0);
                }
                // SEC-1.h: when the sandbox is plumbed and the new dir
                // is a single-component leaf under the sandbox root,
                // route through `mkdirat(dirfd, leaf, 0o777)` so a
                // mid-syscall symlink swap on the leaf cannot redirect
                // the create to an attacker-chosen parent. Multi-
                // component paths fall back to `fs::create_dir_all`,
                // which preserves the parent-walk for `--relative`
                // shapes that `ensure_relative_parents` did not pre-
                // create. The mode argument matches the upstream
                // `mkdir(2)` umask-handling: pass `0o777` and let the
                // active umask trim the bits.
                #[cfg(unix)]
                let create_result = fast_io::mkdirat_via_sandbox_or_fallback(
                    sandbox,
                    dest_dir,
                    relative_path,
                    dir_path,
                    0o777,
                )
                .or_else(|err| {
                    if err.kind() == io::ErrorKind::NotFound {
                        // Multi-component path needs the parent walk.
                        fs::create_dir_all(dir_path)
                    } else {
                        Err(err)
                    }
                });
                #[cfg(not(unix))]
                let create_result = fs::create_dir_all(dir_path);
                if let Err(e) = create_result {
                    // upstream: generator.c:2309-2323 - every mkdir failure
                    // but EEXIST is the directory's own error: reported, its
                    // contents skipped, the run carried on to RERR_PARTIAL.
                    if e.kind() == io::ErrorKind::PermissionDenied {
                        emit_lsm_audit_hint_once();
                    }
                    self.report_mkdir_failure(writer, dest_dir, dir_path, &e);
                    failed_dir_paths.insert(dir_path.clone(), e.to_string());
                    failed_dirs.mark_failed(relative_path);
                    continue;
                }
            }
        }
        for orphan in orphans {
            self.check_deferred_orphan(orphan, failed_dirs)?;
        }

        // upstream: receiver.c:799-801 - every newly created directory
        // (ITEM_IS_NEW) bumps stats.created_dirs, independent of itemize
        // visibility, so the "Number of created files" dir sub-count is correct
        // even without -i. Runs before (and separate from) the itemize gate
        // below, which is skipped when the client did not request itemize output.
        for ((idx, _, dir_path), is_new) in dir_entries.iter().zip(dir_was_new.iter()) {
            if *is_new
                && !failed_dir_paths.contains_key(dir_path)
                && !skipped_existing_dirs.contains(dir_path)
            {
                self.record_created(self.file_list[*idx].mode());
                #[cfg(unix)]
                self.note_created_dir(&self.file_list[*idx]);
            }
        }

        // upstream: generator.c:2305-2308 - emit per-directory itemize rows
        // after the mkdir pass and before metadata application, so the row
        // ordering matches upstream's recv_generator() pass over the flist.
        // Skipped dirs (PermissionDenied during mkdir) do not emit a row.
        // The `should_emit_itemize` gate avoids touching the writer when
        // the client did not request itemize output (or the receiver runs
        // in client mode, where the CLI front-end emits via local-copy
        // records instead of MSG_INFO frames).
        // A daemon receiver with `transfer logging = yes` must itemize every
        // directory for its FLOG write even when the client did not request `-i`
        // (upstream receiver.c:870 `itemizing = logfile_format_has_i`), and a
        // push receiver forwards every directory's row to the client's sender
        // whatever the client asked for (generator.c:3257-3258). Only the
        // client-visible emit stays on `should_emit_itemize()`.
        // The itemize flags each directory reported, by position; `None` where
        // no row was computed, which keeps the xattr apply below.
        let mut dir_iflags: Vec<Option<u32>> = vec![None; dir_entries.len()];
        if self.should_emit_itemize() || self.forwards_itemize_to_sender() || self.daemon_log_active
        {
            for (pos, ((idx, _, dir_path), is_new)) in
                dir_entries.iter().zip(dir_was_new.iter()).enumerate()
            {
                if failed_dir_paths.contains_key(dir_path)
                    || skipped_existing_dirs.contains(dir_path)
                {
                    continue;
                }
                let entry = &self.file_list[*idx];
                // upstream: generator.c:2289-2290 - the destination root the
                // receiver pre-flight-mkdir'd carries FLAG_DIR_CREATED, which
                // forces `statret = -1`: it itemizes as new, like any dir made here.
                let created_root = (self.dest_root
                    == crate::receiver::dest_root::DestRoot::Created)
                    && entry.path().as_os_str() == ".";
                let iflags = if *is_new || created_root {
                    // upstream: generator.c:2306 - new dir is itemize()'d with
                    // statret < 0, which ORs ITEM_LOCAL_CHANGE | ITEM_IS_NEW
                    // and, at :663-665, the xattr report its values ride on.
                    crate::generator::ItemFlags::from_raw(self.itemize_existing_flags(
                        entry,
                        dir_path,
                        None,
                        crate::generator::ItemFlags::ITEM_LOCAL_CHANGE,
                    ))
                } else {
                    // upstream: generator.c:2306-2307 - existing dir is itemize()'d
                    // with statret == 0. itemize() (generator.c:595-661) still
                    // compares the pre-apply dest stat against the sender entry
                    // and sets ITEM_REPORT_{TIME,PERMS,OWNER,GROUP} for any
                    // attribute that differs; the transfer root `.` therefore
                    // reports `.d..t......` when its mtime differs. Compare
                    // against `pre_mkdir_meta` (captured before the mkdir loop
                    // bumped parent mtimes) so an unchanged root does not report
                    // a spurious time change; fall back to a fresh stat only if
                    // the pre-mkdir capture failed. emit_itemize's standard gate
                    // drops the row when nothing differs, and the root-dir
                    // compensation still fires `cd+++++++++ ./` when the
                    // pre-flight mkdir created the root.
                    let raw = match pre_mkdir_meta.get(pos).and_then(Option::as_ref) {
                        Some(meta) => self.itemize_existing_flags(entry, dir_path, Some(meta), 0),
                        None => self.existing_dir_iflags(entry, dir_path),
                    };
                    crate::generator::ItemFlags::from_raw(raw)
                };
                // Deferred on the run_pipelined path so the dir row lands in
                // flist-index order (immediately before its children) at flush
                // time; emitted immediately on every other path. On the daemon-log
                // arm this is a no-op client-side (server, no -i) that only feeds
                // the FLOG hook.
                let _ = self.emit_or_record_itemize(writer, *idx, &iflags, entry);
                self.record_no_transfer_itemize(*idx, iflags.raw());
                dir_iflags[pos] = Some(iflags.raw());
            }
        }

        // Build owned data for parallel metadata application, skipping failed dirs.
        // upstream: rsync.c:745 - `omit_dir_times && S_ISDIR(...)` adds
        // ATTRS_SKIP_MTIME, so a directory's mtime is never applied under -O.
        // `effective_omit_dir_times` also folds in the implicit
        // `--backup`-without-`--backup-dir` rule (options.c:2965-2966), so an
        // empty backed-up directory keeps its wall-clock mtime rather than the
        // source mtime. On a pull the local client IS the receiver and -O rides
        // no wire bit (options.c:3376-3377 gates 'O' on am_sender), so clear
        // preserve_times for the directory apply here, mirroring the local
        // executor's apply_final_directory_metadata.
        let metadata_opts_clone = if self.config.effective_omit_dir_times() {
            metadata_opts.clone().preserve_times(false)
        } else {
            metadata_opts.clone()
        };
        // upstream: generator.c:2341-2350 - grant a transient u+rwx to any
        // directory whose final mode is not writable by us so the receiver can
        // create temp files inside it; the real mode is restored in
        // touch_up_dirs.
        #[cfg(unix)]
        let fake_super = metadata_opts.fake_super_enabled();
        let entry_snapshots: Vec<(
            PathBuf,
            FileEntry,
            Option<XattrList>,
            Option<fast_io::EntryMetadata>,
        )> = dir_entries
            .into_iter()
            .zip(dir_was_new.iter().copied())
            .zip(pre_mkdir_meta)
            .zip(dir_iflags)
            .filter(|((((_, _, dir_path), _), _), _)| {
                !failed_dir_paths.contains_key(dir_path)
                    && !skipped_existing_dirs.contains(dir_path)
            })
            .map(|((((idx, _, dir_path), is_new), pre_mkdir), iflags)| {
                let entry = &self.file_list[idx];
                let xattr_list = iflags
                    .is_none_or(dir_xattrs_reported)
                    .then(|| self.resolve_xattr_list(entry))
                    .flatten();
                let entry = entry.clone();
                // upstream: generator.c:2292 dest_mode(..., statret == 0) -
                // an existing dir keeps its own perms (exists=true), a new
                // dir gets the source mode masked by dflt_perms
                // (exists=false). Supply the pre-transfer stat only for a
                // dir that already existed so the !perms dest_mode() apply
                // takes the exists=true branch and never rewrites its bits.
                // It is the stat taken before the pass above raised the
                // directory, as upstream's `sx` is (generator.c:2153).
                let pre_transfer = if is_new { None } else { pre_mkdir };
                (dir_path, entry, xattr_list, pre_transfer)
            })
            .collect();
        // upstream: generator.c:2341-2350 + generator.c:3084 - the
        // !preserve_perms metadata apply raises a directory lacking owner-rwx;
        // record which strict modes touch_up_dirs must reinstate BEFORE the
        // raise erases the pre-transfer bits. Serial on purpose: the parallel
        // phase below only applies, never decides.
        #[cfg(unix)]
        for (dir_path, entry, _, pre_transfer) in &entry_snapshots {
            self.record_dir_perm_restore(dir_path, entry, metadata_opts, pre_transfer.as_ref());
        }
        // The raise runs after each directory's attributes are set, in flist
        // order, as `recv_generator()` does.
        #[cfg(unix)]
        let mut raises = entry_snapshots
            .iter()
            .map(|(dir_path, entry, _, pre_transfer)| {
                raise_base_mode(metadata_opts, entry, pre_transfer.as_ref())
                    .filter(|&mode| dir_needs_writable_transfer_mode(fake_super, mode))
                    .map(|mode| (dir_path.clone(), mode))
            })
            .collect::<Vec<_>>()
            .into_iter();
        let dir_creation_errors: Vec<(PathBuf, String)> = failed_dir_paths
            .into_iter()
            .map(|(p, error)| {
                let msg = format!(
                    "failed to create directory {}: {error}",
                    self.shown(&p).display()
                );
                (p, msg)
            })
            .collect();

        let acl_cache_clone = acl_cache.cloned();
        let acl_id_map_clone = acl_id_map.cloned();
        let xattr_filter = self.xattr_name_filter_arc();
        let dest_root = dest_dir.to_path_buf();
        let fake_super = self.config.fake_super;
        let am_root = self.config.am_root();
        let results = crate::parallel_io::map_blocking(
            entry_snapshots,
            self.parallel_thresholds
                .for_op(crate::parallel_io::ParallelOp::Metadata),
            move |(dir_path, entry, xattr_list, pre_transfer)| {
                // upstream: generator.c:2331 - set_file_attrs() gets the
                // existing dir's stat, so same_mtime() skips a time it already
                // carries instead of a utimes a non-owner cannot perform.
                if let Err(e) = apply_metadata_with_pre_transfer_stat(
                    &dir_path,
                    &entry,
                    &metadata_opts_clone,
                    pre_transfer.clone(),
                    pre_transfer,
                ) {
                    return Some(DirApplyFailure::Attrs(e));
                }
                // upstream: rsync.c:740 set_xattr() runs before set_acl_fdat()
                // (rsync.c:829), whose result it ignores, so the ACL step runs
                // after a failed list too. rsync_xal_set() removes every name
                // missing from the list except %stat (xattrs.c:1114), so an
                // ACL a --fake-super receiver stored first would be removed.
                let mut xattr_failure = None;
                if let Some(ref xattr_list) = xattr_list {
                    let filter = xattr_filter.as_ref().map(|set| {
                        move |name: &str| set.xattr_name_allowed(name, filters::XattrSide::Receiver)
                    });
                    let filter_ref = filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool);
                    // upstream: rsync_xal_set resolves an abbreviated value
                    // against fnamecmp; a directory is its own basis.
                    if let Err(e) = crate::receiver::apply_xattr_list(
                        &dir_path,
                        xattr_list,
                        true,
                        Some(&dir_path),
                        filter_ref,
                        Some(dest_root.as_path()),
                        am_root,
                    ) {
                        xattr_failure = Some(e.to_string());
                    }
                }
                if let Err(e) = apply_acls_from_receiver_cache(
                    &dir_path,
                    &entry,
                    acl_cache_clone.as_ref(),
                    acl_id_map_clone.as_ref(),
                    true, // directories always follow symlinks
                    Some(dest_root.as_path()),
                    fake_super,
                ) && xattr_failure.is_none()
                {
                    xattr_failure = Some(e.to_string());
                }
                xattr_failure.map(|message| DirApplyFailure::Other(dir_path, message))
            },
        );

        let mut all_errors: Vec<(PathBuf, String)> = Vec::new();
        for failure in results {
            match failure {
                // upstream: generator.c:2331 set_file_attrs() on the directory;
                // its chown/utimes/chmod arms are rsyserr(FERROR_XFER).
                Some(DirApplyFailure::Attrs(error)) => {
                    let _ = self.emit_generator_attrs_failure(writer, dest_dir, &error);
                }
                Some(DirApplyFailure::Other(path, message)) => all_errors.push((path, message)),
                None => {}
            }
            #[cfg(unix)]
            if let Some(Some((dir_path, mode))) = raises.next() {
                self.raise_dir_for_transfer(writer, sandbox, dest_dir, &dir_path, mode);
            }
        }
        all_errors.extend(dir_creation_errors);
        Ok(all_errors)
    }

    /// Creates the still-missing implied parent directories of `--relative`
    /// path components.
    ///
    /// When `--relative` is active the file list may contain entries with deep
    /// paths (`a/b/c/file.txt`). With `--no-implied-dirs` at protocol < 30 the
    /// intermediate directories (`a/`, `a/b/`, `a/b/c/`) never appear as
    /// directory entries, so nothing else would create them. This method fills
    /// exactly that gap.
    ///
    /// It is a **fallback, not a pre-pass**: the caller must run it *after* the
    /// file list's own directory entries have been created and itemized. That
    /// ordering is upstream's. `recv_generator()` walks the file list in order;
    /// a directory entry is created and itemized by `gen_entry_mkdir()`
    /// (`generator.c:2309`) when its own entry is reached, and the parent
    /// `make_path()` at `generator.c:2096-2111` fires only for an entry whose
    /// `do_stat_at(dn, ...)` still reports the parent absent. Running it first
    /// pre-empts the directory pass: the directories then already exist when
    /// they are classified, so a real run reports `.d..t......` where its own
    /// `--dry-run` (which skips destination writes) reports `cd+++++++++`, and
    /// the unconfined `create_dir` displaces the confined `mkdirat` that the
    /// classified path would have issued.
    ///
    /// Uses a set to track already-created paths, avoiding redundant `mkdir`
    /// syscalls when many entries share common parent directories.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2096-2111` - `make_path(fname, MKP_DROP_NAME |
    ///   MKP_SKIP_SLASH)` for a parent that `do_stat_at()` reports missing
    /// - `generator.c:2312-2314` - retry `gen_entry_mkdir()` after `make_path()`
    ///   when `relative_paths` and the initial mkdir returns `ENOENT`
    /// - `util1.c:242` / `util1.c:281` - every component `make_path()` creates
    ///   goes through `do_mkdir_at()`, i.e. the confined mkdir, never a bare
    ///   `mkdir(2)`. `syscall.c:2610 do_mkdir_at()` opens the parent with
    ///   `owner_walk_parent()` and issues `mkdirat()` against that dirfd, so a
    ///   symlinked component cannot redirect the create out of the module.
    pub(in crate::receiver) fn ensure_relative_parents<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        failed_dirs: &FailedDirectories,
        writer: &mut W,
    ) {
        self.ensure_relative_parents_in_range(
            0..self.file_list.len(),
            dest_dir,
            #[cfg(unix)]
            sandbox,
            failed_dirs,
            writer,
        );
    }

    /// [`ensure_relative_parents`](Self::ensure_relative_parents) restricted to
    /// the flat-index range `[range.start, range.end)`. The dedupe set is
    /// per call; an ancestor an earlier range already created is caught by
    /// the `exists()` probe instead, so the directories made are the same.
    pub(in crate::receiver) fn ensure_relative_parents_in_range<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        range: std::ops::Range<usize>,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        failed_dirs: &FailedDirectories,
        writer: &mut W,
    ) {
        if !self.config.flags.relative || self.config.flags.skip_dest_writes() {
            return;
        }

        let mut created: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

        for entry in &self.file_list[range] {
            let relative_path = entry.path();
            // upstream: generator.c:2096 - make_path() runs only for an entry
            // with a mode; a missing-arg entry (mode 0) never makes its parents.
            if relative_path.as_os_str() == "." || entry.mode() == 0 {
                continue;
            }
            // upstream: generator.c:2026-2036 - an entry below a directory that
            // could not be made returns before its parent is made.
            if failed_dirs.failed_ancestor(relative_path).is_some() {
                continue;
            }

            // Collect all ancestor directories that need creation.
            // For path "a/b/c/file.txt", we need "a/", "a/b/", "a/b/c/".
            // For directory entry "a/b/c/", we need "a/", "a/b/".
            // Every entry needs only its parents here: a directory itself is
            // created by create_directories / create_directory_incremental.
            let target = match relative_path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => continue,
            };

            // Walk up the path to find the deepest ancestor that needs creation.
            // Build the list of paths to create from shallowest to deepest.
            let mut ancestors_to_create: Vec<(PathBuf, &Path)> = Vec::new();
            let mut current = target;
            loop {
                let abs_path = dest_dir.join(current);
                if created.contains(&abs_path)
                    || self.relative_parent_present(
                        dest_dir,
                        &abs_path,
                        #[cfg(unix)]
                        sandbox,
                    )
                {
                    break;
                }
                ancestors_to_create.push((abs_path, current));
                match current.parent() {
                    Some(p) if !p.as_os_str().is_empty() => current = p,
                    _ => break,
                }
            }

            // Create from shallowest to deepest. Each component goes through
            // the confined mkdir, mirroring `make_path()`'s use of
            // `do_mkdir_at()` (util1.c:242/281) rather than a bare `mkdir(2)`.
            for (dir_path, rel_path) in ancestors_to_create.into_iter().rev() {
                #[cfg(unix)]
                let create_result = fast_io::mkdirat_via_sandbox_or_fallback(
                    sandbox, dest_dir, rel_path, &dir_path, 0o777,
                );
                #[cfg(not(unix))]
                let create_result = {
                    let _ = rel_path;
                    fs::create_dir(&dir_path)
                };
                if let Err(e) = create_result
                    && e.kind() != io::ErrorKind::AlreadyExists
                {
                    // upstream: generator.c:2107-2110 - a failed make_path()
                    // names the entry's directory, not the component it stopped at.
                    let what = format!(
                        "recv_generator: mkdir {} failed",
                        self.full_fname_in_dest(dest_dir, &dest_dir.join(target))
                    );
                    let shown = fast_io::refusal_errno::reported_refusal(&e);
                    let _ =
                        self.emit_generator_error_xfer(writer, &what, shown.as_ref().unwrap_or(&e));
                    break;
                }
                created.insert(dir_path);
            }
        }
    }

    /// Reports a directory `mkdir` that failed for want of resources - the
    /// confined walk's depth ceiling among them - and announces that its
    /// contents are skipped.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2309-2323` - `rsyserr(FERROR_XFER, errno,
    ///   "recv_generator: mkdir %s failed", ...)`, then `skipping_dir_contents`
    /// - `syscall.c:3478-3484` - `ds_push()` fails with `ENOMEM` at the
    ///   1024-level ceiling
    fn report_mkdir_failure<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        dest_dir: &Path,
        dir_path: &Path,
        error: &io::Error,
    ) {
        let what = format!(
            "recv_generator: mkdir {} failed",
            self.full_fname_in_dest(dest_dir, dir_path)
        );
        let shown = fast_io::refusal_errno::reported_refusal(error);
        let _ = self.emit_generator_error_xfer(writer, &what, shown.as_ref().unwrap_or(error));
        let _ = self.emit_error_line(
            writer,
            "*** Skipping any contents from this failed directory ***\n",
        );
    }

    /// Whether a `--relative` parent is already there, by the stat upstream
    /// makes before `make_path()`: through the confined walk, following only
    /// the final component, so a parent reached through a symlinked ancestor
    /// that leaves the destination counts as absent.
    ///
    /// upstream: generator.c:2096-2097 - `do_stat_at(dn, &sx.st) < 0`
    fn relative_parent_present(
        &self,
        dest_dir: &Path,
        parent: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    ) -> bool {
        #[cfg(unix)]
        return super::dest_lstat(sandbox, dest_dir, parent, true).is_ok();
        #[cfg(not(unix))]
        {
            let _ = dest_dir;
            parent.exists()
        }
    }

    /// Creates a single directory during incremental processing.
    ///
    /// Returns `Ok(None)` when the directory is not created: a failure marks it
    /// failed, an `--existing` skip marks it missing (see
    /// `FailedDirectories::is_missing_or_below`) and an `--ignore-existing` skip
    /// marks it kept (see `FailedDirectories::is_kept`), which are no errors.
    /// Returns `Ok(Some((true, iflags)))` when a new directory was created.
    /// Returns `Ok(Some((false, iflags)))` when an existing directory had
    /// metadata applied. In both cases `iflags` are the raw itemize flags the
    /// caller should emit: for a new dir, `ITEM_LOCAL_CHANGE | ITEM_IS_NEW`;
    /// for an existing dir, the attribute-diff flags computed against the
    /// pre-apply destination stat (`ITEM_REPORT_{TIME,PERMS,OWNER,GROUP}`),
    /// mirroring upstream's `itemize()` at `generator.c:2306` which runs before
    /// `set_file_attrs` (`generator.c:2331`). Only returns `Err` for
    /// unrecoverable errors.
    ///
    /// Under `--dry-run` / `--list-only` the destination is left untouched: no
    /// `mkdir`, no symlink removal, no metadata. The classification, the
    /// returned `iflags`, and the `is_new` flag that drives the caller's
    /// created-directory tally are still computed, so a dry run reports exactly
    /// what a real run would create.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:1965` - `recv_generator()` creates directories
    /// - `generator.c:2309-2314` - retry `mkdir` after `make_path()`
    /// - `generator.c:2305-2308` - `itemize()` before metadata application
    /// - `syscall.c:2588-2590` - `do_mkdir()` is a no-op under `dry_run`, so
    ///   `itemize()` and the receiver's `created_dirs` tally still run
    #[allow(clippy::too_many_arguments)]
    pub(in crate::receiver) fn create_directory_incremental<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        dest_dir: &Path,
        entry: &FileEntry,
        writer: &mut W,
        metadata_opts: &MetadataOptions,
        failed_dirs: &mut FailedDirectories,
        acl_cache: Option<&LiveAclCache>,
        acl_id_map: Option<&AclIdMapper>,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    ) -> io::Result<Option<(bool, u32)>> {
        let relative_path = entry.path();
        let dir_path = if relative_path.as_os_str() == "." {
            dest_dir.to_path_buf()
        } else {
            dest_dir.join(relative_path)
        };

        // upstream: generator.c:2026-2036 - an entry below a directory
        // --existing skipped returns early and silently.
        if failed_dirs.is_missing_or_below(entry.path()) {
            return Ok(None);
        }
        // upstream: generator.c:2238 - an implied parent under
        // --no-implied-dirs is left as the destination has it.
        if self.skips_implied_dir(entry) {
            return Ok(None);
        }
        // Check if parent is under a failed directory
        if let Some(failed_parent) = failed_dirs.failed_ancestor(entry.path()) {
            if self.config.flags.verbose && self.config.connection.client_mode {
                info_log!(
                    Skip,
                    1,
                    "skipping directory {} (parent {} failed)",
                    entry.path().display(),
                    failed_parent.display()
                );
            }
            failed_dirs.mark_failed(entry.path());
            return Ok(None);
        }

        // upstream: generator.c:2165-2220 - the existence gate reads the lstat
        // taken before the symlink obstacle is removed below. Only `--existing`
        // makes the directory `skip_dir`, which the missing-ancestor check above
        // stands for; `--ignore-existing` skips this one name. Neither skip is a
        // failure: generator.c:2165-2218 never sets io_error.
        if let Some(skip) =
            self.skip_non_regular_by_existence_gate(&mut *writer, entry, dest_dir, &dir_path)
        {
            match skip {
                ExistenceSkip::NotCreatingNew => failed_dirs.mark_missing(entry.path()),
                ExistenceSkip::Exists => failed_dirs.mark_kept(entry.path()),
            }
            return Ok(None);
        }

        // Try to create the directory.
        //
        // SEC-1.h: when the sandbox is plumbed and the new dir is a
        // single-component leaf under the sandbox root, route through
        // `mkdirat(dirfd, leaf, 0o777)` so a mid-syscall symlink swap
        // on the leaf cannot redirect the create to an attacker-chosen
        // parent. Multi-component paths fall back to
        // `fs::create_dir_all`, which preserves the parent-walk for
        // `--relative` shapes.
        // upstream: generator.c:2153 / 2276-2279 - lstat-classify the
        // destination so a symlink-to-directory is replaced by a real directory
        // unless --keep-dirlinks follows it.
        //
        // upstream: generator.c:2276-2279 - a failed
        // `delete_item(..., DEL_FOR_DIR)` goes to `skipping_dir_contents`, so
        // the directory and its contents are skipped and the error is reported.
        // This is the incremental-recursion twin of the `create_directories`
        // arm above; both previously recovered via a FOLLOWING `exists()`,
        // which reports the un-removed symlink as an existing directory and
        // walks the transfer straight through it.
        let dir_dest = match self.classify_dir_destination(
            &mut *writer,
            &dir_path,
            #[cfg(unix)]
            sandbox,
            dest_dir,
            relative_path,
        ) {
            Ok(dest) => dest,
            Err(_) => {
                // upstream: generator.c:2277-2278 - delete_item() has printed
                // why; `skipping_dir_contents` (generator.c:2323) adds this
                // notice.
                let _ = self.emit_error_line(
                    writer,
                    "*** Skipping any contents from this failed directory ***\n",
                );
                emit_lsm_audit_hint_once();
                failed_dirs.mark_failed(entry.path());
                return Ok(None);
            }
        };
        let is_new = dir_dest.needs_mkdir();
        // upstream: generator.c:2305-2308 - itemize() runs before set_file_attrs
        // (generator.c:2331), so compute the itemize flags from the pre-apply
        // destination stat here. A new dir reports ITEM_LOCAL_CHANGE|ITEM_IS_NEW
        // (`cd+++++++++`); an existing dir reports the attribute-diff flags
        // (ITEM_REPORT_{TIME,PERMS,OWNER,GROUP}) so a differing root `.` mtime
        // emits `.d..t......`. For an existing dir the stat must be read now,
        // before apply_metadata_with_pre_transfer_stat below overwrites the mtime.
        // upstream: generator.c:2289-2290 - the destination root the receiver
        // pre-flight-mkdir'd carries FLAG_DIR_CREATED, so it itemizes as new.
        let created_root = (self.dest_root == crate::receiver::dest_root::DestRoot::Created)
            && relative_path.as_os_str() == ".";
        let iflags: u32 = if is_new || created_root {
            self.itemize_existing_flags(
                entry,
                &dir_path,
                None,
                crate::generator::ItemFlags::ITEM_LOCAL_CHANGE,
            )
        } else {
            self.existing_dir_iflags(entry, &dir_path)
        };
        // upstream: syscall.c:2588-2590 - `do_mkdir()` (reached from
        // `do_mkdir_at()`) returns 0 without touching the filesystem when
        // `dry_run` is set, and `rsync.c:532-533 set_file_attrs()` returns early
        // the same way, while `generator.c:2305-2308 itemize()` still runs above.
        // A dry run therefore reports the directory it *would* create - itemize
        // row and created-dir tally intact - without creating it. Placed after
        // the classification and the `iflags` computation so both survive; an
        // early return here would silence output upstream still prints.
        let skip_dest_writes = self.config.flags.skip_dest_writes();
        if is_new && !skip_dest_writes {
            #[cfg(unix)]
            let create_result = fast_io::mkdirat_via_sandbox_or_fallback(
                sandbox,
                dest_dir,
                relative_path,
                &dir_path,
                0o777,
            )
            .or_else(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    fs::create_dir_all(&dir_path)
                } else {
                    Err(err)
                }
            });
            #[cfg(not(unix))]
            let create_result = fs::create_dir_all(&dir_path);
            if let Err(e) = create_result {
                // upstream: generator.c:2309-2323 - every mkdir failure but
                // EEXIST is reported and the directory's contents skipped, as
                // in `create_directories` above. A refusal stays loud: it
                // prints and finishes the run with RERR_PARTIAL.
                self.report_mkdir_failure(writer, dest_dir, &dir_path, &e);
                failed_dirs.mark_failed(entry.path());
                return Ok(None);
            }
        }

        // upstream: rsync.c:532-533 - `set_file_attrs()` returns early under
        // dry_run, so no metadata, xattrs, or ACLs reach the destination.
        if !skip_dest_writes {
            self.apply_incremental_dir_metadata(
                #[cfg(unix)]
                sandbox,
                dest_dir,
                &dir_path,
                entry,
                metadata_opts,
                is_new,
                dir_xattrs_reported(iflags),
                acl_cache,
                acl_id_map,
                writer,
            );
        }

        // The plain-`-v` directory name is NOT emitted here. Its caller
        // (`run_pipelined_incremental`) decides it from `verbose_dir_name_lines`
        // against the pre-transfer stat, exactly as `run_pipelined` does, so an
        // unchanged directory stays silent (upstream names a directory only when
        // `set_file_attrs()` changed it, generator.c:2331-2334) and the name can
        // be interleaved with `--progress` in flist order. Naming it here also
        // ran after this call's own metadata apply, which is too late to observe
        // the pre-transfer state.
        Ok(Some((is_new, iflags)))
    }

    /// Applies metadata, xattrs, and cached ACLs to one directory created or
    /// reused by [`Self::create_directory_incremental`].
    ///
    /// Every failure is non-fatal: the transfer continues with the remaining
    /// entries. A refused chown, chgrp, utimes or chmod and a refused `u+rwx`
    /// raise ([`Self::raise_dir_for_transfer`]) are `FERROR_XFER` lines; any
    /// other attribute failure is a verbose warning.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2331` - `set_file_attrs()` after the directory mkdir
    /// - `generator.c:2292` - `dest_mode(..., statret == 0)` keeps an existing
    ///   directory's own permission bits when `--perms` is not in effect
    /// - `generator.c:2341-2350` - transient `u+rwx` grant after the attrs,
    ///   undone by [`Self::touch_up_dirs`]
    /// - `xattrs.c:set_xattr()` - xattrs are applied after metadata
    #[allow(clippy::too_many_arguments)]
    fn apply_incremental_dir_metadata<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        dest_dir: &Path,
        dir_path: &Path,
        entry: &FileEntry,
        metadata_opts: &MetadataOptions,
        is_new: bool,
        xattrs_reported: bool,
        acl_cache: Option<&LiveAclCache>,
        acl_id_map: Option<&AclIdMapper>,
        writer: &mut W,
    ) {
        // upstream: generator.c:2292 dest_mode(..., statret == 0) - supply the
        // pre-transfer stat only for a dir that already existed so the !perms
        // dest_mode() apply keeps its own permission bits (exists=true) instead
        // of rewriting them; a freshly created dir (is_new) uses exists=false.
        let pre_transfer = if is_new {
            None
        } else {
            pre_transfer_stat(
                #[cfg(unix)]
                sandbox,
                dest_dir,
                dir_path,
            )
        };
        // upstream: generator.c:2341-2350 + generator.c:3084 - record the
        // strict mode touch_up_dirs must reinstate before the !preserve_perms
        // apply below raises the directory to owner-rwx.
        #[cfg(unix)]
        self.record_dir_perm_restore(dir_path, entry, metadata_opts, pre_transfer.as_ref());
        #[cfg(unix)]
        let raise_from = raise_base_mode(metadata_opts, entry, pre_transfer.as_ref());
        // upstream: generator.c:2331 - set_file_attrs() gets the existing
        // dir's stat, so same_mtime() skips a time it already carries.
        if let Err(e) = apply_metadata_with_pre_transfer_stat(
            dir_path,
            entry,
            metadata_opts,
            pre_transfer.clone(),
            pre_transfer,
        ) {
            // upstream: rsync.c:697-699, :812, :845-847 - a refused chown,
            // chgrp, utimes or chmod is FERROR_XFER, as on the
            // create_directories path.
            if e.is_set_file_attrs_failure() {
                let _ = self.emit_generator_attrs_failure(writer, dest_dir, &e);
            } else if self.config.flags.verbose && self.config.connection.client_mode {
                info_log!(
                    Misc,
                    1,
                    "warning: metadata error for {}: {}",
                    self.shown(dir_path).display(),
                    e
                );
            }
        } else if xattrs_reported && let Some(ref xattr_list) = self.resolve_xattr_list(entry) {
            // upstream: rsync.c:740 set_xattr() runs before set_acl_fdat()
            // (rsync.c:829).
            let filter = self.xattr_name_filter().map(|set| {
                move |name: &str| set.xattr_name_allowed(name, filters::XattrSide::Receiver)
            });
            let filter_ref = filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool);
            // upstream: rsync_xal_set resolves an abbreviated value against
            // fnamecmp; a directory is its own basis.
            if let Err(e) = crate::receiver::apply_xattr_list(
                dir_path,
                xattr_list,
                true,
                Some(dir_path),
                filter_ref,
                Some(dest_dir),
                self.config.am_root(),
            ) && self.config.flags.verbose
                && self.config.connection.client_mode
            {
                info_log!(
                    Misc,
                    1,
                    "warning: xattr error for {}: {}",
                    self.shown(dir_path).display(),
                    e
                );
            }
        }

        if let Err(e) = apply_acls_from_receiver_cache(
            dir_path,
            entry,
            acl_cache,
            acl_id_map,
            true,
            Some(dest_dir),
            self.config.fake_super,
        ) && self.config.flags.verbose
            && self.config.connection.client_mode
        {
            info_log!(
                Misc,
                1,
                "warning: ACL error for {}: {}",
                self.shown(dir_path).display(),
                e
            );
        }

        #[cfg(unix)]
        if let Some(mode) = raise_from.filter(|&mode| {
            dir_needs_writable_transfer_mode(metadata_opts.fake_super_enabled(), mode)
        }) {
            self.raise_dir_for_transfer(writer, sandbox, dest_dir, dir_path, mode);
        }
    }

    /// Raises a directory its owner cannot fully use to `mode | S_IRWXU` so
    /// entries can be written inside it, reporting a refused chmod the way
    /// upstream does. [`Self::touch_up_dirs`] restores the real mode.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2341-2350` - after `set_file_attrs()`, a failed
    ///   `gen_entry_chmod()` is `rsyserr(FERROR_XFER, errno, "failed to modify
    ///   permissions on %s", full_fname(fname))`; the transfer goes on and
    ///   exits `RERR_PARTIAL` (23)
    #[cfg(unix)]
    fn raise_dir_for_transfer<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        sandbox: Option<&fast_io::DirSandbox>,
        dest_dir: &Path,
        dir_path: &Path,
        mode: u32,
    ) {
        if let Err(error) = super::dest_chmod(sandbox, dest_dir, dir_path, mode | 0o700) {
            let what = format!(
                "failed to modify permissions on {}",
                self.full_fname_in_dest(dest_dir, dir_path)
            );
            let _ = self.emit_generator_error_xfer(writer, &what, &error);
        }
    }

    /// Restores directory permissions and mtimes after all file transfers
    /// complete.
    ///
    /// Two repairs happen here, both undoing side effects of the transfer:
    ///
    /// - **Permissions.** A directory whose final mode is not writable by us
    ///   was granted a transient `u+rwx` during creation (see
    ///   [`dir_needs_writable_transfer_mode`]) so the receiver could create
    ///   temp files inside it. The real, restrictive mode is reinstated here.
    /// - **Mtimes.** Writing files into a directory updates its mtime to the
    ///   current time (OS behavior). Each directory's mtime is re-set from the
    ///   file-list entry.
    ///
    /// The flist is walked in reverse (deepest first) so a parent's mtime is
    /// not clobbered when a child directory under it is later re-touched.
    ///
    /// The permission repair is gated on `-p` (`--perms`) and skipped for
    /// root / `--fake-super`; the mtime repair is gated on `-t` (`--times`)
    /// and skipped when backups without a backup-dir are active. Both are
    /// skipped for dry-run.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3055-3101` - `touch_up_dirs(dir_flist, -1)` iterates in
    ///   reverse order and repairs perms then times.
    /// - `generator.c:3084` - `fix_dir_perms = !am_root && !(mode &
    ///   S_IWUSR)` restores the real directory mode.
    /// - `generator.c:3085` - `need_retouch_dir_times` gating:
    ///   `preserve_mtimes && !omit_dir_times`.
    /// - `generator.c:3102` - the retouch loop pokes `maybe_send_keepalive`
    ///   every `loopchk_limit` iterations so a remote sender's `--timeout` does
    ///   not fire while the generator re-sets directory mtimes/perms across a
    ///   large tree without writing anything to the socket.
    pub(in crate::receiver) fn touch_up_dirs<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        writer: &mut W,
        failed_dirs: &FailedDirectories,
    ) {
        if self.config.flags.skip_dest_writes() {
            return;
        }

        // upstream: generator.c:3279 - need_retouch_dir_times =
        // preserve_mtimes && !omit_dir_times. `effective_omit_dir_times` folds
        // in the implicit `--backup`-without-`--backup-dir` rule
        // (options.c:2965-2966, generator.c:2259), so the same predicate governs
        // both this retouch pass and the creation-time apply above.
        let retouch_times = self.config.flags.times && !self.config.effective_omit_dir_times();

        // upstream: generator.c:3084-3089 - restore the strict dest_mode()
        // result on the !preserve_perms directories the metadata apply raised
        // to owner-rwx at first visit (recorded then, because the raise erases
        // a pre-existing directory's own bits). Deepest-first so a parent's
        // restore cannot strip the search permission a child's restore still
        // needs.
        #[cfg(unix)]
        {
            let mut recorded = std::mem::take(
                &mut *self
                    .dir_perm_restores
                    .lock()
                    .expect("dir_perm_restores poisoned"),
            );
            recorded.sort_by_key(|r| std::cmp::Reverse(r.0.components().count()));
            for (dir_path, mode) in recorded {
                let _ = writer.maybe_send_keepalive_once_written();
                if let Err(e) = super::dest_chmod(sandbox, dest_dir, &dir_path, mode) {
                    debug_log!(
                        Recv,
                        1,
                        "touch_up_dirs: failed to restore perms on {}: {}",
                        self.shown(&dir_path).display(),
                        e
                    );
                }
            }
        }

        // upstream: generator.c:3084 - fix_dir_perms = !am_root && !(mode &
        // S_IWUSR). This walk reads the flist mode directly, which is only the
        // applied mode under --perms; the !preserve_perms restores were drained
        // from the recorded list above.
        #[cfg(unix)]
        let retouch_perms =
            self.config.flags.perms && !self.config.fake_super && !metadata::am_root();
        #[cfg(not(unix))]
        let retouch_perms = false;

        if !retouch_times && !retouch_perms {
            return;
        }

        // Iterate in reverse so deepest directories are touched first.
        // upstream: generator.c:3071 walks `for (i = start; i <= end; i++)` in
        // list order. Deviation from upstream: oc walks in reverse.
        let released = self.released_dirs.iter().map(|(_, e)| e);
        for entry in released.chain(self.file_list.iter()).rev() {
            // upstream: generator.c:3071-3105 - touch_up_dirs() counts every
            // entry it walks and pokes a keepalive each time the count reaches
            // loopchk_limit, so a remote sender does not time out while this
            // final metadata pass walks a large tree. A no-op without --timeout.
            let _ = self.touch_up_keepalive_tick(writer);
            // upstream: generator.c:3076 - implied parents are not re-timed.
            if !entry.is_dir() || self.skips_implied_dir(entry) {
                continue;
            }

            let relative_path = entry.path();
            // upstream: generator.c:3085 - a directory flagged
            // FLAG_MISSING_DIR is not retouched: one that could not be made
            // (generator.c:2322), one `--existing` skipped (generator.c:2176),
            // or one below either (generator.c:2029). What stands at its path,
            // if anything, is not the directory this entry describes.
            if failed_dirs.failed_ancestor(relative_path).is_some()
                || failed_dirs.is_missing_or_below(relative_path)
                || failed_dirs.is_kept(relative_path)
            {
                continue;
            }
            let dir_path = if relative_path.as_os_str() == "." {
                dest_dir.to_path_buf()
            } else {
                dest_dir.join(relative_path)
            };

            // upstream: generator.c:3088-3089 - restore the real mode before
            // the mtime repair. Only directories that lack the user write bit
            // were tweaked, so only those are chmod'd back.
            #[cfg(unix)]
            if retouch_perms
                && (entry.permissions() & 0o200) == 0
                && let Err(e) = super::dest_chmod(sandbox, dest_dir, &dir_path, entry.permissions())
            {
                debug_log!(
                    Recv,
                    1,
                    "touch_up_dirs: failed to restore perms on {}: {}",
                    self.shown(&dir_path).display(),
                    e
                );
            }

            if !retouch_times {
                continue;
            }

            let mtime = filetime::FileTime::from_unix_time(entry.mtime(), entry.mtime_nsec());

            // upstream: generator.c:3092-3097 - gen_entry_stat() then
            // gen_entry_set_times() only when mtime_differs(); a directory that
            // can no longer be stat'd is left alone. Neither call follows a
            // symlink that --keep-dirlinks kept at the directory's name.
            #[cfg(unix)]
            let needs_update =
                super::dest_lstat(sandbox, dest_dir, &dir_path, false).is_ok_and(|meta| {
                    let (secs, nanos) = (meta.mtime(), meta.mtime_nsec());
                    filetime::FileTime::from_unix_time(secs, nanos as u32) != mtime
                });
            #[cfg(not(unix))]
            let is_root = dir_path == dest_dir;
            #[cfg(not(unix))]
            let needs_update = if is_root {
                fs::metadata(&dir_path)
            } else {
                fs::symlink_metadata(&dir_path)
            }
            .is_ok_and(|meta| fast_io::modified_filetime(&meta) != mtime);

            #[cfg(unix)]
            let set_mtime = || super::dest_set_mtime(sandbox, dest_dir, &dir_path, mtime);
            #[cfg(not(unix))]
            let set_mtime = || fast_io::set_path_times(&dir_path, None, Some(mtime), is_root);
            if needs_update && let Err(e) = set_mtime() {
                debug_log!(
                    Recv,
                    1,
                    "touch_up_dirs: failed to set mtime on {}: {}",
                    self.shown(&dir_path).display(),
                    e
                );
            }
        }
    }
}

/// Emits the LSM audit-log hint at most once per process when a mandatory
/// access control LSM is active.
///
/// Called from receiver code paths that swallow a
/// `io::ErrorKind::PermissionDenied` to keep the transfer going. The hint
/// points the operator at `ausearch -m AVC -ts recent` so they can
/// correlate the EACCES with an LSM AVC denial without re-running with
/// verbose tracing. The hint is purely informational and is suppressed
/// when:
///
/// - [`fast_io::lsm::has_mandatory_lsm`] reports no mandatory LSM is
///   loaded (the kernel `EACCES` was generated by classic POSIX
///   permission checks, not an LSM policy decision worth correlating),
/// - the helper has already emitted on this process (single-shot via
///   `OnceLock`) so high file counts do not flood the log,
/// - the host is not Linux (no `/sys/kernel/security/lsm`, so the
///   classifier returns `false` by construction).
fn emit_lsm_audit_hint_once() {
    use std::sync::OnceLock;
    static EMITTED: OnceLock<()> = OnceLock::new();
    if EMITTED.get().is_some() {
        return;
    }
    if !fast_io::lsm::has_mandatory_lsm() {
        return;
    }
    if EMITTED.set(()).is_err() {
        // Another thread won the race; their emission counts.
        return;
    }
    info_log!(
        Misc,
        1,
        "operation denied (EACCES). If an LSM is active on this host, \
         check the audit log: ausearch -m AVC -ts recent"
    );
}

#[cfg(test)]
mod touch_up_dirs_tests {
    use std::ffi::OsString;
    use std::fs;

    use filetime::FileTime;
    use protocol::ProtocolVersion;
    use protocol::flist::FileEntry;

    use crate::config::ServerConfig;
    use crate::flags::ParsedServerFlags;
    use crate::handshake::HandshakeResult;
    use crate::receiver::ReceiverContext;
    use crate::role::ServerRole;

    fn handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    fn config_with_times(times: bool) -> ServerConfig {
        ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-r".to_owned(),
            flags: ParsedServerFlags {
                times,
                recursive: true,
                ..ParsedServerFlags::default()
            },
            args: vec![OsString::from(".")],
            ..Default::default()
        }
    }

    /// A directory skipped under `--existing` (`ignore_non_existing`) must not
    /// be reported as a "failed to create directory" error. Upstream sets
    /// `skip_dir` / `FLAG_MISSING_DIR` and never touches `io_error`
    /// (generator.c:2165-2176), so the non-incremental `create_directories`
    /// pass on a remote pull must return an empty error vec for such a dir.
    ///
    /// This is the load-bearing regression: folding the benign skip into the
    /// error set set `IOERR_GENERAL`, which surfaced as `RERR_PARTIAL` (exit
    /// 23) once the client honoured the receiver's `io_error`. That broke a
    /// plain `--existing --include='*/' --exclude='*'` pull, which must exit 0
    /// exactly like upstream.
    #[test]
    fn create_directories_existing_only_missing_dir_is_not_an_error() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let mut config = config_with_times(false);
        config.file_selection.existing_only = true;

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![FileEntry::new_directory("missing".into(), 0o755)].into();

        let opts = metadata::MetadataOptions::default();
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let errors = ctx
            .create_directories(
                dest,
                &opts,
                None,
                None,
                &mut crate::receiver::directory::FailedDirectories::new(),
                &mut writer,
                #[cfg(unix)]
                None,
            )
            .expect("create_directories succeeds");

        assert!(
            errors.is_empty(),
            "--existing skip of a missing directory must not produce an error \
             (would set IOERR_GENERAL -> exit 23): {errors:?}"
        );
        assert!(
            !dest.join("missing").exists(),
            "--existing must not create the missing directory"
        );
    }

    /// Runs `create_directories` over an existing directory `d` whose sender
    /// entry carries `user.oc_probe=v`, delivered through the receiver's own
    /// file-list reader, and returns how many xattr lists the receiver applied.
    #[cfg(target_os = "linux")]
    fn xattr_applies_for_dir(ctx: &ReceiverContext, dest: &std::path::Path) -> u64 {
        let before = crate::receiver::xattr_apply_totals();
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let errors = ctx
            .create_directories(
                dest,
                &metadata::MetadataOptions::default(),
                None,
                None,
                &mut crate::receiver::directory::FailedDirectories::new(),
                &mut writer,
                None,
            )
            .expect("create_directories succeeds");
        assert!(errors.is_empty(), "{errors:?}");
        crate::receiver::xattr_apply_totals() - before
    }

    /// An up-to-date directory's xattr list is not rewritten on a resync; a
    /// directory whose list differs is.
    ///
    /// upstream: generator.c:655-659 sets `ITEM_REPORT_XATTR` on an existing
    /// entry only when `xattr_diff()` finds a difference, and the generator's
    /// own `set_file_attrs()` for a directory passes no `fnamecmp`, so
    /// `set_xattr()` does not run there (rsync.c:739). The list reaches a
    /// directory only through receiver.c:992-997, which calls
    /// `set_file_attrs(fname, file, NULL, fname, 0)` for an item that was not
    /// transferred when `ITEM_REPORT_XATTR` is set.
    ///
    /// Why it matters: rewriting an unchanged list costs a setxattr per name
    /// per directory on every resync, and with --fake-super it rewrote the
    /// stored ACL away. Both sides are asserted, so the test fails if the skip
    /// is removed (the second run applies again) and if the counter stops
    /// counting (the differing list reports no apply).
    ///
    /// Linux-only: macOS attaches `com.apple.provenance`, which the sender
    /// side of this fixture does not carry.
    #[cfg(target_os = "linux")]
    #[test]
    fn create_directories_applies_xattrs_only_to_a_reported_directory() {
        use std::io::Cursor;

        use protocol::xattr::{XattrEntry, XattrList};

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let dir_path = dest.join("d");
        fs::create_dir(&dir_path).unwrap();
        let stale = XattrList::with_entries(vec![XattrEntry::new(
            b"user.oc_probe".to_vec(),
            b"stale".to_vec(),
        )]);
        if let Err(e) = metadata::apply_xattrs_from_list(
            &dir_path,
            &stale,
            true,
            None,
            None,
            None,
            protocol::AmRoot::Unprivileged,
        ) {
            eprintln!(
                "SKIP create_directories_applies_xattrs_only_to_a_reported_directory: \
                 the temp filesystem refuses user xattrs ({e})"
            );
            return;
        }

        let mut config = config_with_times(false);
        config.flags.xattrs = true;
        config.flags.xattrs_level = 1;
        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        assert!(
            ctx.forwards_itemize_to_sender(),
            "the fixture needs itemize flags computed for every directory"
        );

        let mut entry = FileEntry::new_directory("d".into(), 0o755);
        entry.set_xattr_list(XattrList::with_entries(vec![XattrEntry::new(
            b"user.oc_probe".to_vec(),
            b"v".to_vec(),
        )]));
        let mut wire = Vec::new();
        let mut flist_writer =
            protocol::flist::FileListWriter::new(ctx.protocol()).with_preserve_xattrs(true);
        flist_writer.write_entry(&mut wire, &entry).unwrap();
        flist_writer.write_end(&mut wire, None).unwrap();
        let mut reader = ctx.build_flist_reader();
        let received = reader
            .read_entry_with_flist(&mut Cursor::new(wire), &[])
            .unwrap()
            .expect("one entry");
        ctx.flist_reader_cache = Some(reader);
        ctx.file_list = vec![received].into();

        assert_eq!(
            xattr_applies_for_dir(&ctx, dest),
            1,
            "a directory whose list differs from the sender's must get the list"
        );
        assert_eq!(
            xattr_applies_for_dir(&ctx, dest),
            0,
            "an up-to-date directory's xattr list must not be rewritten on a resync"
        );

        metadata::apply_xattrs_from_list(
            &dir_path,
            &stale,
            true,
            None,
            None,
            None,
            protocol::AmRoot::Unprivileged,
        )
        .unwrap();
        assert_eq!(
            xattr_applies_for_dir(&ctx, dest),
            1,
            "a directory whose list changed since the last run must get the list again"
        );
    }

    /// A directory whose xattr list the kernel refuses still gets its
    /// `--fake-super` ACL stash, and the refused list is what gets reported.
    ///
    /// upstream: rsync.c:740 ignores `set_xattr()`'s result, so
    /// `set_acl_fdat()` (rsync.c:829) runs after a failed list as well. Why it
    /// matters: the list is applied before the ACL so the stash survives
    /// `rsync_xal_set()`'s removal of unlisted names (xattrs.c:1114); a
    /// directory path that returned on the list error would lose the ACL
    /// whenever one name is refused.
    #[cfg(all(target_os = "linux", feature = "acl"))]
    #[test]
    fn create_directories_refused_xattr_list_still_applies_the_acl() {
        use std::io::Cursor;

        use protocol::acl::{AclCache, IdAccess, RsyncAcl};
        use protocol::xattr::{XattrEntry, XattrList};

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        // An existing directory whose list differs from the sender's, so the
        // generator reports it and the receiver applies the list.
        let dir_path = dest.join("d");
        fs::create_dir(&dir_path).unwrap();
        if let Err(e) = xattr::set(&dir_path, "user.oc_probe", b"stale") {
            eprintln!(
                "SKIP create_directories_refused_xattr_list_still_applies_the_acl: \
                 the temp filesystem refuses user xattrs ({e})"
            );
            return;
        }

        let mut config = config_with_times(false);
        config.flags.xattrs = true;
        config.flags.xattrs_level = 1;
        config.fake_super = true;
        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);

        // XATTR_NAME_MAX is 255: the kernel refuses this name with ERANGE.
        let mut refused = b"user.".to_vec();
        refused.resize(300, b'n');
        let mut entry = FileEntry::new_directory("d".into(), 0o755);
        entry.set_xattr_list(XattrList::with_entries(vec![XattrEntry::new(
            refused,
            b"v".to_vec(),
        )]));
        let mut wire = Vec::new();
        let mut flist_writer =
            protocol::flist::FileListWriter::new(ctx.protocol()).with_preserve_xattrs(true);
        flist_writer.write_entry(&mut wire, &entry).unwrap();
        flist_writer.write_end(&mut wire, None).unwrap();
        let mut reader = ctx.build_flist_reader();
        let mut received = reader
            .read_entry_with_flist(&mut Cursor::new(wire), &[])
            .unwrap()
            .expect("one entry");

        let mut acl = RsyncAcl::from_mode(0o755);
        acl.names.push(IdAccess::user(54_321, 0x04));
        let mut cache = AclCache::new();
        received.set_acl_ndx(cache.store_access(acl));
        ctx.flist_reader_cache = Some(reader);
        ctx.file_list = vec![received].into();
        let acl_cache = std::sync::Arc::new(std::sync::RwLock::new(cache));

        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let errors = ctx
            .create_directories(
                dest,
                &metadata::MetadataOptions::default(),
                Some(&acl_cache),
                None,
                &mut crate::receiver::directory::FailedDirectories::new(),
                &mut writer,
                None,
            )
            .expect("create_directories succeeds");
        assert!(
            !errors.is_empty(),
            "the refused xattr list must be reported"
        );
        assert!(
            xattr::get(&dir_path, "user.rsync.%aacl").unwrap().is_some(),
            "a failed xattr list must not skip the directory's ACL step"
        );
    }

    /// A refused obstruction removal must be REPORTED, not laundered into
    /// "the destination already exists".
    ///
    /// upstream: generator.c:2276-2279 - when
    /// `delete_item(..., del_opts | DEL_FOR_DIR)` fails, upstream does
    /// `goto skipping_dir_contents`; it never re-probes the destination and
    /// carries on. oc previously recovered with
    /// `.unwrap_or_else(|_| if dir_path.exists() { Existing } else { Missing })`,
    /// and `exists()` FOLLOWS symlinks - so the very entry whose removal had
    /// just been denied reported back as an existing directory, the transfer
    /// proceeded through a peer-controlled symlink, and the errno was
    /// discarded. That discarded errno is what made a denied `unlink` surface
    /// three layers later as an opaque EXDEV from the confined walk.
    ///
    /// The fixture denies the removal with a read-only parent, which is the
    /// portable stand-in for any refusal - a confined-walk rejection or a
    /// syscall-filter denial reaches the same arm. The refusal is reachable
    /// here because nothing raises the parent first: in a whole transfer the
    /// parent's own entry is raised to `u+w` before its children are visited
    /// (generator.c:2341-2350).
    ///
    /// The three frames are upstream's, in its order and on its channels:
    /// delete.c:373-374 `rsyserr(FERROR_XFER, errno, "delete_file: %s(%s)
    /// failed", what, fbuf)`, delete.c:394-396 `rprintf(FERROR_XFER, "could not
    /// make way for %s %s: %s\n", ...)` with `desc = "directory"`
    /// (delete.c:388), and the `skipping_dir_contents` notice at `FERROR`
    /// (generator.c:2323).
    #[cfg(unix)]
    #[test]
    fn a_refused_obstruction_removal_is_reported_not_reclassified() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        /// Records each error frame with the channel it was sent on.
        #[derive(Default)]
        struct FrameCapture(Vec<(&'static str, String)>);
        impl std::io::Write for FrameCapture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl crate::writer::MsgInfoSender for FrameCapture {
            fn send_msg_error_xfer(&mut self, data: &[u8]) -> std::io::Result<()> {
                self.0
                    .push(("FERROR_XFER", String::from_utf8_lossy(data).into_owned()));
                Ok(())
            }
            fn send_msg_error(&mut self, data: &[u8]) -> std::io::Result<()> {
                self.0
                    .push(("FERROR", String::from_utf8_lossy(data).into_owned()));
                Ok(())
            }
        }

        if metadata::am_root() {
            // root bypasses the directory write bit, so the fixture cannot
            // deny the removal and the cell would pass vacuously.
            return;
        }

        for obstacle_is_symlink in [true, false] {
            let dir = test_support::create_tempdir();
            let dest = dir.path();
            let obstacle = dest.join("d");
            if obstacle_is_symlink {
                let target = dest.join("real");
                fs::create_dir(&target).unwrap();
                symlink(&target, &obstacle).unwrap();
            } else {
                fs::write(&obstacle, b"not a directory").unwrap();
            }

            // Deny the unlink by removing write permission from the parent.
            let original = fs::metadata(dest).unwrap().permissions();
            fs::set_permissions(dest, fs::Permissions::from_mode(0o555)).unwrap();
            // The errno tail is whatever this system reports for the refusal.
            let refusal = fs::remove_file(&obstacle).expect_err("the parent denies the unlink");

            let hs = handshake();
            let mut ctx = ReceiverContext::new_for_test(&hs, config_with_times(false));
            ctx.file_list = vec![FileEntry::new_directory("d".into(), 0o755)].into();

            let opts = metadata::MetadataOptions::default();
            let mut writer = FrameCapture::default();
            let errors = ctx.create_directories(
                dest,
                &opts,
                None,
                None,
                &mut crate::receiver::directory::FailedDirectories::new(),
                &mut writer,
                #[cfg(unix)]
                None,
            );

            // Restore before asserting so a failure does not leave the tempdir
            // undeletable.
            fs::set_permissions(dest, original).unwrap();

            let errors = errors.expect("create_directories returns the error set, not Err");
            assert!(
                !errors.is_empty(),
                "a denied obstruction removal must be reported so io_error reaches \
                 the exit code; reclassifying it as an existing directory walks the \
                 transfer through the surviving symlink"
            );
            assert_eq!(
                fs::symlink_metadata(&obstacle)
                    .expect("the entry still exists")
                    .file_type()
                    .is_symlink(),
                obstacle_is_symlink,
                "the fixture is only meaningful while the removal actually failed"
            );
            assert_eq!(
                writer.0,
                [
                    (
                        "FERROR_XFER",
                        format!(
                            "rsync: [generator] delete_file: unlink(d) failed: {}\n",
                            logging::upstream_errno_text(&refusal)
                        ),
                    ),
                    (
                        "FERROR_XFER",
                        "could not make way for new directory: d\n".to_owned(),
                    ),
                    (
                        "FERROR",
                        "*** Skipping any contents from this failed directory ***\n".to_owned(),
                    ),
                ],
                "obstacle_is_symlink={obstacle_is_symlink}"
            );
        }
    }

    /// A directory is made inside an existing one its owner cannot write to,
    /// with and without `-p`, and the parent ends with its real mode.
    ///
    /// upstream: generator.c:2341-2350 raises a directory to `mode | S_IRWXU`
    /// when it is visited, before the entries below it, and `touch_up_dirs()`
    /// restores it (generator.c:3084-3089). This pass makes every directory of
    /// the list before any of them gets its attributes, so the raise has to
    /// happen as each existing directory is passed, or the child's mkdir is
    /// refused.
    #[cfg(unix)]
    #[test]
    fn a_child_is_made_under_an_existing_unwritable_directory() {
        use std::os::unix::fs::PermissionsExt;

        if metadata::am_root() {
            // root is never refused, so the cell would pass without the raise.
            return;
        }

        for preserve_perms in [true, false] {
            let dir = test_support::create_tempdir();
            let dest = dir.path();
            let parent = dest.join("ro");
            fs::create_dir(&parent).unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();

            let hs = handshake();
            let mut config = config_with_times(false);
            config.flags.perms = preserve_perms;
            let mut ctx = ReceiverContext::new_for_test(&hs, config);
            ctx.file_list = vec![
                FileEntry::new_directory("ro".into(), 0o555),
                FileEntry::new_directory("ro/sub".into(), 0o755),
            ]
            .into();

            let opts = metadata::MetadataOptions::default().preserve_permissions(preserve_perms);
            let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
            let mut failed = crate::receiver::directory::FailedDirectories::new();
            let errors = ctx
                .create_directories(dest, &opts, None, None, &mut failed, &mut writer, None)
                .expect("create_directories succeeds");
            assert!(errors.is_empty(), "perms={preserve_perms}: {errors:?}");
            assert!(
                parent.join("sub").is_dir(),
                "perms={preserve_perms}: the child must be made"
            );

            ctx.touch_up_dirs(dest, None, &mut writer, &failed);
            let mode = fs::metadata(&parent).unwrap().permissions().mode() & 0o7777;
            // Restore before asserting so a failure leaves a removable tempdir.
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                mode, 0o555,
                "perms={preserve_perms}: the parent must end with its real mode"
            );
        }
    }

    /// A directory that could not be made is left alone by the final retouch,
    /// so whatever still stands at its path keeps its own mode and time.
    ///
    /// upstream: generator.c:3085 - `touch_up_dirs()` skips every entry that
    /// carries `FLAG_MISSING_DIR`, which `skipping_dir_contents` sets
    /// (generator.c:2322). Retouching it stamped the directory's time, and
    /// under `-p` its mode, on the file whose removal had been refused.
    ///
    /// The removal is refused by a read-only parent. That is reachable here
    /// because nothing raises the parent first: in a whole transfer the
    /// parent's own entry is raised to `u+w` before its children are visited.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_could_not_be_made_is_not_retouched() {
        use std::os::unix::fs::PermissionsExt;

        if metadata::am_root() {
            // root bypasses the directory write bit, so nothing is refused.
            return;
        }

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let obstacle = dest.join("d");
        fs::write(&obstacle, b"not a directory").unwrap();
        fs::set_permissions(&obstacle, fs::Permissions::from_mode(0o644)).unwrap();
        let own_time = FileTime::from_unix_time(1_546_300_800, 0);
        test_support::file_times::set_file_mtime(&obstacle, own_time).unwrap();

        let original = fs::metadata(dest).unwrap().permissions();
        fs::set_permissions(dest, fs::Permissions::from_mode(0o555)).unwrap();

        let mut entry = FileEntry::new_directory("d".into(), 0o555);
        entry.set_mtime(1_577_836_800, 0);
        let hs = handshake();
        let mut config = config_with_times(true);
        config.flags.perms = true;
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![entry].into();

        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let mut failed = crate::receiver::directory::FailedDirectories::new();
        let created = ctx.create_directories(
            dest,
            &metadata::MetadataOptions::default(),
            None,
            None,
            &mut failed,
            &mut writer,
            None,
        );
        fs::set_permissions(dest, original).unwrap();
        created.expect("create_directories returns the error set, not Err");
        assert_eq!(failed.count(), 1, "the removal must have been refused");

        ctx.touch_up_dirs(dest, None, &mut writer, &failed);

        let meta = fs::symlink_metadata(&obstacle).unwrap();
        assert!(meta.is_file(), "the obstacle is still the regular file");
        assert_eq!(
            test_support::file_times::mtime_of(&meta),
            own_time,
            "the file must keep its own mtime"
        );
        assert_eq!(
            meta.permissions().mode() & 0o7777,
            0o644,
            "the file must keep its own mode"
        );
    }

    /// On the default incremental path a directory whose `-p` chmod and
    /// `u+rwx` raise are both refused reports upstream's two `FERROR_XFER`
    /// lines in upstream's order and fails the run with code 23, instead of
    /// passing silently and leaving every file below it to fail with no stated
    /// cause. Root takes no raise, so it reports the first line only.
    ///
    /// upstream: rsync.c:838-848 (`set_file_attrs()` chmod) and
    /// generator.c:2341-2350 (the raise, gated on `!am_root`). Both chmods are
    /// refused because the directory is gone, the one refusal a test can
    /// provoke without a directory owned by someone else.
    #[cfg(unix)]
    #[test]
    fn a_refused_dir_chmod_reports_set_then_modify_permissions() {
        #[derive(Default)]
        struct ErrorCapture(Vec<String>);
        impl std::io::Write for ErrorCapture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl crate::writer::MsgInfoSender for ErrorCapture {
            fn send_msg_error_xfer(&mut self, data: &[u8]) -> std::io::Result<()> {
                self.0.push(String::from_utf8_lossy(data).into_owned());
                Ok(())
            }
        }

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let gone = dest.join("ro");
        let entry = FileEntry::new_directory("ro".into(), 0o555);

        let hs = handshake();
        let mut config = config_with_times(false);
        config.flags.perms = true;
        let ctx = ReceiverContext::new_for_test(&hs, config);
        let opts = metadata::MetadataOptions::default()
            .preserve_permissions(true)
            .preserve_times(false);
        let mut writer = ErrorCapture::default();
        ctx.apply_incremental_dir_metadata(
            None,
            dest,
            &gone,
            &entry,
            &opts,
            true,
            true,
            None,
            None,
            &mut writer,
        );

        let line = |what: &str| {
            format!(
                "rsync: [generator] {what} \"{}\": No such file or directory (2)\n",
                gone.display()
            )
        };
        let mut expected = vec![line("failed to set permissions on")];
        if !metadata::am_root() {
            expected.push(line("failed to modify permissions on"));
        }
        assert_eq!(writer.0, expected, "am_root={}", metadata::am_root());
        assert!(
            ctx.got_xfer_error.get(),
            "the refusal must end the run with code 23"
        );
    }

    /// A directory whose stat fails with anything but ENOENT is not fatal: the
    /// mkdir that follows fails, is reported, and the directory joins the
    /// failed set so its contents are skipped.
    ///
    /// upstream: generator.c:2153-2154 leaves the entry to `gen_entry_mkdir()`
    /// and generator.c:2309-2323 reports `recv_generator: mkdir %s failed`,
    /// sets `skip_dir` and continues; only the end-of-run exit is 23. The
    /// fixture puts a regular file where a parent belongs, so the stat and the
    /// mkdir of `afile/sub` both fail ENOTDIR.
    #[cfg(unix)]
    #[test]
    fn a_failed_directory_stat_marks_it_failed_instead_of_aborting() {
        /// Captures the error frames a server-mode receiver sends.
        #[derive(Default)]
        struct ErrorCapture(Vec<String>);
        impl std::io::Write for ErrorCapture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl crate::writer::MsgInfoSender for ErrorCapture {
            fn send_msg_error_xfer(&mut self, data: &[u8]) -> std::io::Result<()> {
                self.0.push(String::from_utf8_lossy(data).into_owned());
                Ok(())
            }
            fn send_msg_error(&mut self, data: &[u8]) -> std::io::Result<()> {
                self.0.push(String::from_utf8_lossy(data).into_owned());
                Ok(())
            }
        }
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        fs::write(dest.join("afile"), b"not a directory").expect("plant regular file");

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config_with_times(false));
        ctx.file_list = vec![FileEntry::new_directory("afile/sub".into(), 0o755)].into();

        let opts = metadata::MetadataOptions::default();
        let mut writer = ErrorCapture::default();
        let mut failed = crate::receiver::directory::FailedDirectories::new();
        ctx.create_directories(
            dest,
            &opts,
            None,
            None,
            &mut failed,
            &mut writer,
            #[cfg(unix)]
            None,
        )
        .expect("a failed mkdir is reported per directory, not propagated");
        let errors = writer.0.concat();
        assert!(
            errors.contains("recv_generator: mkdir ")
                && errors.contains("afile/sub\" failed: Not a directory (20)"),
            "the mkdir failure must be reported, not silently folded: {errors:?}"
        );
        assert!(
            errors.contains("*** Skipping any contents from this failed directory ***"),
            "{errors:?}"
        );

        assert!(
            failed
                .failed_ancestor(std::path::Path::new("afile/sub/child"))
                .is_some(),
            "entries below the failed directory must be skipped"
        );
    }

    /// Regression: creating a child subdirectory inside an already-present
    /// transfer root bumps the root's on-disk mtime. The batch
    /// `create_directories` pass mkdir's every directory before it itemizes any,
    /// so re-stat'ing the root afterwards observed the bumped mtime and produced
    /// a spurious `.d..t...... ./` row that upstream never emits. Upstream's
    /// `itemize()` runs when the generator first reaches each entry, before its
    /// children are created (`generator.c:2305-2308`, before `set_file_attrs`),
    /// so an unchanged root reports no time change. The receiver must compare a
    /// directory against its pre-mkdir stat: an unchanged root emits no row even
    /// when a brand-new child subdir is created inside it, while a genuinely
    /// new child still itemizes as created.
    #[cfg(unix)]
    #[test]
    fn create_directories_unchanged_root_not_itemized_after_child_mkdir() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();

        // Pin the pre-existing transfer-root mtime to a fixed value so the
        // sender entry below can match it exactly.
        let root_secs: i64 = 1_577_836_800; // 2020-01-01 00:00:00 UTC
        test_support::file_times::set_file_mtime(dest, FileTime::from_unix_time(root_secs, 0))
            .unwrap();

        let mut config = config_with_times(true);
        config.flags.info_flags.itemize = true;
        config.connection.client_mode = true;

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        // Record rendered rows under their flist index instead of writing to the
        // process stdout, so the test can inspect exactly what was itemized.
        ctx.defer_itemize = true;

        // Transfer root `.` (index 0) carries the SAME mtime as the on-disk dest
        // root; the new child subdir `sub` (index 1) is created inside it, which
        // bumps the root's on-disk mtime mid-pass.
        let mut root_entry = FileEntry::new_directory(".".into(), 0o755);
        root_entry.set_mtime(root_secs, 0);
        ctx.file_list = vec![root_entry, FileEntry::new_directory("sub".into(), 0o755)].into();

        let opts = metadata::MetadataOptions::default();
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        ctx.create_directories(
            dest,
            &opts,
            None,
            None,
            &mut crate::receiver::directory::FailedDirectories::new(),
            &mut writer,
            #[cfg(unix)]
            None,
        )
        .expect("create_directories succeeds");

        // Proof the root's on-disk mtime was bumped mid-pass: the child exists.
        assert!(dest.join("sub").is_dir(), "child subdir must be created");

        let rows = ctx.itemize_rows.borrow();
        // Root `.` (index 0) is unchanged relative to the sender, so comparing
        // against the pre-mkdir stat yields no significant flags and no row.
        if let Some(lines) = rows.get(&0) {
            assert!(
                lines.is_empty(),
                "unchanged transfer root must not itemize (got {lines:?})"
            );
        }
        // The genuinely new child subdir (index 1) still reports the creation
        // glyph - the fix must not suppress legitimate directory itemization.
        assert_eq!(
            rows.get(&1).map_or_default(Vec::as_slice),
            ["cd+++++++++ sub/\n"],
            "a newly created child subdir must still itemize as created"
        );
    }

    /// After writing files into a directory, the OS clobbers the directory
    /// mtime with the current time. `touch_up_dirs` must re-apply the
    /// original mtime from the file list entry.
    ///
    /// upstream: generator.c:3055-3101 - touch_up_dirs()
    #[test]
    fn restores_directory_mtime_after_file_writes() {
        let dir = test_support::create_tempdir();
        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();

        // Write a file into the directory to clobber its mtime.
        fs::write(sub.join("file.txt"), b"hello").unwrap();

        // The desired mtime is in the past (2020-01-01 00:00:00 UTC).
        let desired_secs: i64 = 1_577_836_800;
        let mut entry = FileEntry::new_directory("subdir".into(), 0o755);
        entry.set_mtime(desired_secs, 0);

        let hs = handshake();
        let config = config_with_times(true);
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![entry].into();

        ctx.touch_up_dirs(
            dir.path(),
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );

        let meta = fs::metadata(&sub).unwrap();
        let actual = test_support::file_times::mtime_of(&meta);
        let expected = FileTime::from_unix_time(desired_secs, 0);
        assert_eq!(
            actual, expected,
            "directory mtime should be restored to the file list value"
        );
    }

    /// Under `--omit-dir-times` the retouch pass must NOT re-apply the source
    /// directory mtime, leaving the directory at its (current) on-disk mtime.
    ///
    /// upstream: generator.c:3279 - `need_retouch_dir_times = preserve_mtimes
    /// && !omit_dir_times`. On a remote pull the local client IS the receiver
    /// and `-O` never rides the wire (options.c:3376-3377 gates the compact
    /// 'O' on am_sender), so the receiver config must carry `omit_dir_times`
    /// and honor it here. Regression guard for the remote pull that applied the
    /// source directory mtime despite `-O`.
    #[test]
    fn omit_dir_times_skips_directory_mtime_restore() {
        let dir = test_support::create_tempdir();
        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("file.txt"), b"hello").unwrap();

        // Source mtime is in the past; with -O it must NOT be applied.
        let source_secs: i64 = 1_577_836_800;
        let mut entry = FileEntry::new_directory("subdir".into(), 0o755);
        entry.set_mtime(source_secs, 0);

        let hs = handshake();
        let mut config = config_with_times(true);
        config.flags.omit_dir_times = true;
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![entry].into();

        ctx.touch_up_dirs(
            dir.path(),
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );

        let meta = fs::metadata(&sub).unwrap();
        let actual = test_support::file_times::mtime_of(&meta);
        let source_mtime = FileTime::from_unix_time(source_secs, 0);
        assert_ne!(
            actual, source_mtime,
            "under --omit-dir-times the source directory mtime must NOT be applied"
        );
    }

    /// The raise gate mirrors upstream's (`generator.c:2341`): a non-root
    /// receiver without `--fake-super`, and a directory that lacks full user
    /// `rwx`. It has no `--perms` condition; that option only decides which mode
    /// is tested, the entry's or the one an existing directory keeps.
    #[cfg(unix)]
    #[test]
    fn writable_transfer_mode_helper_matches_upstream_gate() {
        use std::os::unix::fs::PermissionsExt;

        let root = metadata::am_root();
        assert_eq!(super::dir_needs_writable_transfer_mode(false, 0o555), !root);
        assert!(!super::dir_needs_writable_transfer_mode(false, 0o755));
        assert!(!super::dir_needs_writable_transfer_mode(true, 0o555));

        let dir = test_support::create_tempdir();
        let existing = dir.path().join("d");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o577)).unwrap();
        let stat = fast_io::EntryMetadata::from(fs::metadata(&existing).unwrap());
        let entry = FileEntry::new_directory("d".into(), 0o755);
        let user = metadata::MetadataOptions::new()
            .preserve_permissions(false)
            .super_mode(Some(false));
        let perms = user.clone().preserve_permissions(true);
        assert_eq!(
            super::raise_base_mode(&perms, &entry, Some(&stat)),
            Some(0o755)
        );
        assert_eq!(
            super::raise_base_mode(&user, &entry, Some(&stat)),
            Some(0o577)
        );
        assert_eq!(super::raise_base_mode(&user, &entry, None), None);
        let superuser = user.super_mode(Some(true));
        assert_eq!(
            super::raise_base_mode(&superuser, &entry, Some(&stat)),
            None
        );
    }

    /// Regression for the `mkstemp ... Permission denied` (#250) data bug: a
    /// source directory with a read-only mode (e.g. `0555`) must still be
    /// writable while the receiver creates files inside it, then be restored
    /// to its restrictive mode afterward.
    ///
    /// upstream: generator.c:2341-2350 (grant `u+rwx`) + generator.c:3084
    /// (`fix_dir_perms` restore in touch_up_dirs).
    #[cfg(unix)]
    #[test]
    fn readonly_dir_is_writable_during_transfer_then_restored() {
        use std::os::unix::fs::PermissionsExt;

        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let mut config = config_with_times(false);
        config.flags.perms = true;

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        // Read-only directory mode: r-xr-xr-x, no user write bit.
        ctx.file_list = vec![FileEntry::new_directory("sub".into(), 0o555)].into();

        let opts = metadata::MetadataOptions::default();
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        ctx.create_directories(
            dest,
            &opts,
            None,
            None,
            &mut crate::receiver::directory::FailedDirectories::new(),
            &mut writer,
            #[cfg(unix)]
            None,
        )
        .expect("create_directories succeeds");

        // During the transfer window the directory must be writable so the
        // receiver can create a temp file inside it. Under a non-root test
        // runner this only holds because of the u+rwx tweak; under root the
        // write always succeeds. Either way, creating a file must not fail.
        let sub = dest.join("sub");
        fs::write(sub.join("file.txt"), b"payload")
            .expect("must be able to create files in a read-only-mode dir mid-transfer");

        // After the transfer the restrictive mode must be reinstated (skipped
        // under root / --fake-super, matching upstream fix_dir_perms).
        ctx.touch_up_dirs(
            dest,
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );
        if !metadata::am_root() {
            let mode = fs::metadata(&sub).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o555,
                "restrictive directory mode must be restored after transfer"
            );
        }
    }

    /// The `!preserve_perms` counterpart of the test above: a fresh directory
    /// must land upstream's `dest_mode()` result, raised to owner-rwx for the
    /// transfer window and restored by `touch_up_dirs` only when owner-write
    /// is absent. Entry mode 0o500 pins all three: dest_mode gives 0o500
    /// (dflt_perms always carries the owner bits), the raise makes 0o700 of
    /// it (generator.c:2341-2350), and fix_dir_perms restores 0o500
    /// (generator.c:3084). Measured against rsync 3.5.0 over rsh: `-r` src
    /// dir 0o555 -> dest 0o555, src 0o400 -> 0o400; the pre-fix receiver left
    /// the mkdirat(0o777) umask default.
    #[cfg(unix)]
    #[test]
    fn fresh_dir_without_perms_lands_dest_mode_raised_then_restored() {
        use std::os::unix::fs::PermissionsExt;

        if metadata::am_root() {
            return; // the raise/restore dance is gated on !am_root.
        }

        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let config = config_with_times(false);
        assert!(!config.flags.perms, "fixture must run without --perms");

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![FileEntry::new_directory("sub".into(), 0o500)].into();

        let opts = metadata::MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_times(false);
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        ctx.create_directories(
            dest,
            &opts,
            None,
            None,
            &mut crate::receiver::directory::FailedDirectories::new(),
            &mut writer,
            #[cfg(unix)]
            None,
        )
        .expect("create_directories succeeds");

        let sub = dest.join("sub");
        let during = fs::metadata(&sub).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            during, 0o700,
            "during the transfer the dir carries dest_mode | S_IRWXU"
        );
        fs::write(sub.join("file.txt"), b"payload")
            .expect("must be able to create files inside mid-transfer");
        fs::remove_file(sub.join("file.txt")).expect("drop probe file");

        ctx.touch_up_dirs(
            dest,
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );
        let mode = fs::metadata(&sub).unwrap().permissions().mode() & 0o777;
        let _ = fs::set_permissions(&sub, fs::Permissions::from_mode(0o755));
        assert_eq!(
            mode, 0o500,
            "touch_up_dirs must reinstate the strict dest_mode() result"
        );
    }

    /// Owner-writable-but-not-executable entry under `!preserve_perms`: the
    /// raise fires but the restore must NOT (fix_dir_perms requires
    /// `!(file->mode & S_IWUSR)`, generator.c:3084). Measured against rsync
    /// 3.5.0 over rsh: `-r` src dir 0o644 -> dest 0o744.
    #[cfg(unix)]
    #[test]
    fn owner_writable_dir_without_perms_keeps_the_raise_residue() {
        use std::os::unix::fs::PermissionsExt;

        if metadata::am_root() {
            return;
        }

        let dir = test_support::create_tempdir();
        let dest = dir.path();

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config_with_times(false));
        ctx.file_list = vec![FileEntry::new_directory("sub".into(), 0o644)].into();

        let opts = metadata::MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_times(false);
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        ctx.create_directories(
            dest,
            &opts,
            None,
            None,
            &mut crate::receiver::directory::FailedDirectories::new(),
            &mut writer,
            #[cfg(unix)]
            None,
        )
        .expect("create_directories succeeds");
        ctx.touch_up_dirs(
            dest,
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );

        let mode = fs::metadata(dest.join("sub")).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o744,
            "owner-write blocks the restore, so the raise residue sticks"
        );
    }

    /// A PRE-EXISTING read-only directory under `!preserve_perms`: dest_mode's
    /// exists arm keeps its own 0o555 (rsync.c:475-485), the raise makes it
    /// writable for the transfer, and `touch_up_dirs` restores the recorded
    /// 0o555 - the mode is recoverable only at first-visit time, which is
    /// what [`ReceiverContext::record_dir_perm_restore`] exists for. Measured
    /// against rsync 3.5.0 over rsh: pre-existing 0o555 root, `-r` -> rc 0,
    /// files transferred, root restored to 0o555; the pre-fix receiver failed
    /// the writes with EACCES.
    #[cfg(unix)]
    #[test]
    fn preexisting_readonly_dir_without_perms_is_raised_then_restored() {
        use std::os::unix::fs::PermissionsExt;

        if metadata::am_root() {
            return;
        }

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let sub = dest.join("sub");
        fs::create_dir(&sub).expect("pre-create sub");
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).expect("chmod sub");

        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config_with_times(false));
        // The sender's mode differs on purpose: the exists arm must keep the
        // destination's own 0o555, not adopt the sender's 0o755.
        ctx.file_list = vec![FileEntry::new_directory("sub".into(), 0o755)].into();

        let opts = metadata::MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_times(false);
        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        ctx.create_directories(
            dest,
            &opts,
            None,
            None,
            &mut crate::receiver::directory::FailedDirectories::new(),
            &mut writer,
            #[cfg(unix)]
            None,
        )
        .expect("create_directories succeeds");

        fs::write(sub.join("file.txt"), b"payload")
            .expect("the raise must make the read-only dir writable mid-transfer");
        fs::remove_file(sub.join("file.txt")).expect("drop probe file");

        ctx.touch_up_dirs(
            dest,
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );
        let mode = fs::metadata(&sub).unwrap().permissions().mode() & 0o777;
        let _ = fs::set_permissions(&sub, fs::Permissions::from_mode(0o755));
        assert_eq!(
            mode, 0o555,
            "the pre-transfer bits must be restored from the recorded strict mode"
        );
    }

    /// When `--times` is not set, `touch_up_dirs` must be a no-op.
    #[test]
    fn skipped_when_times_not_set() {
        let dir = test_support::create_tempdir();
        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();

        // Record the current mtime before touch_up_dirs.
        let before = test_support::file_times::mtime_of(&fs::metadata(&sub).unwrap());

        let desired_secs: i64 = 1_577_836_800;
        let mut entry = FileEntry::new_directory("subdir".into(), 0o755);
        entry.set_mtime(desired_secs, 0);

        let hs = handshake();
        let config = config_with_times(false);
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![entry].into();

        ctx.touch_up_dirs(
            dir.path(),
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );

        let after = test_support::file_times::mtime_of(&fs::metadata(&sub).unwrap());
        assert_eq!(
            before, after,
            "directory mtime must not change when --times is off"
        );
    }

    /// Deepest directories must be processed first so that setting a parent
    /// mtime is not immediately clobbered by a child directory mtime update.
    #[test]
    fn processes_deepest_directories_first() {
        let dir = test_support::create_tempdir();
        let parent = dir.path().join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();

        // Write into child to clobber parent mtime.
        fs::write(child.join("file.txt"), b"data").unwrap();

        let parent_secs: i64 = 1_577_836_800;
        let child_secs: i64 = 1_577_923_200; // one day later

        let mut parent_entry = FileEntry::new_directory("parent".into(), 0o755);
        parent_entry.set_mtime(parent_secs, 0);

        let mut child_entry = FileEntry::new_directory("parent/child".into(), 0o755);
        child_entry.set_mtime(child_secs, 0);

        let hs = handshake();
        let config = config_with_times(true);
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        // Parent comes first in file list (natural order).
        ctx.file_list = vec![parent_entry, child_entry].into();

        ctx.touch_up_dirs(
            dir.path(),
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );

        let parent_actual = test_support::file_times::mtime_of(&fs::metadata(&parent).unwrap());
        let child_actual = test_support::file_times::mtime_of(&fs::metadata(&child).unwrap());

        assert_eq!(
            parent_actual,
            FileTime::from_unix_time(parent_secs, 0),
            "parent directory mtime must be restored"
        );
        assert_eq!(
            child_actual,
            FileTime::from_unix_time(child_secs, 0),
            "child directory mtime must be restored"
        );
    }

    /// The root directory entry (path = ".") must map to `dest_dir` itself.
    #[test]
    fn handles_dot_directory_entry() {
        let dir = test_support::create_tempdir();

        let desired_secs: i64 = 1_577_836_800;
        let mut entry = FileEntry::new_directory(".".into(), 0o755);
        entry.set_mtime(desired_secs, 0);

        let hs = handshake();
        let config = config_with_times(true);
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![entry].into();

        ctx.touch_up_dirs(
            dir.path(),
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );

        let actual = test_support::file_times::mtime_of(&fs::metadata(dir.path()).unwrap());
        let expected = FileTime::from_unix_time(desired_secs, 0);
        assert_eq!(actual, expected, "dest_dir mtime should match '.' entry");
    }

    /// An existing `sub` dir whose mtime shares the entry's second but not its
    /// nanoseconds.
    fn subsecond_skewed_dir() -> (tempfile::TempDir, std::path::PathBuf, FileEntry) {
        let dir = test_support::create_tempdir();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        test_support::file_times::set_file_mtime(
            &sub,
            FileTime::from_unix_time(1_700_000_000, 400_000_000),
        )
        .unwrap();
        let mut entry = FileEntry::new_directory("sub".into(), 0o755);
        entry.set_mtime(1_700_000_000, 0);
        (dir, sub, entry)
    }

    /// upstream: generator.c:2331 hands an existing dir's stat to
    /// set_file_attrs(), whose same_mtime() (rsync.c:494 -> util1.c:1867
    /// same_time()) treats a same-second mtime as equal under the default
    /// --modify-window, so no utimes is issued. A root daemon dropped to
    /// `nobody` over a root-owned module dir depends on that skip: the utimes
    /// would fail with EPERM and turn a clean push into exit 23.
    #[test]
    fn existing_dir_within_modify_window_is_not_restamped() {
        let (dir, sub, entry) = subsecond_skewed_dir();
        let hs = handshake();
        let mut ctx = ReceiverContext::new_for_test(&hs, config_with_times(true));
        ctx.file_list = vec![entry].into();
        let opts = ctx.build_metadata_options();

        ctx.create_directories(
            dir.path(),
            &opts,
            None,
            None,
            &mut crate::receiver::directory::FailedDirectories::new(),
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            #[cfg(unix)]
            None,
        )
        .expect("create_directories succeeds");

        let actual = test_support::file_times::mtime_of(&fs::metadata(&sub).unwrap());
        assert_eq!(actual, FileTime::from_unix_time(1_700_000_000, 400_000_000));
    }

    /// The incremental (INC_RECURSE) directory path applies the same
    /// same_mtime() skip as the batch path above.
    #[test]
    fn incremental_existing_dir_within_modify_window_is_not_restamped() {
        let (dir, sub, entry) = subsecond_skewed_dir();
        let hs = handshake();
        let ctx = ReceiverContext::new_for_test(&hs, config_with_times(true));
        let opts = ctx.build_metadata_options();

        ctx.create_directory_incremental(
            dir.path(),
            &entry,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &opts,
            &mut crate::receiver::directory::FailedDirectories::new(),
            None,
            None,
            #[cfg(unix)]
            None,
        )
        .expect("create_directory_incremental succeeds");

        let actual = test_support::file_times::mtime_of(&fs::metadata(&sub).unwrap());
        assert_eq!(actual, FileTime::from_unix_time(1_700_000_000, 400_000_000));
    }

    /// Non-directory entries in the file list must be ignored.
    #[test]
    fn ignores_non_directory_entries() {
        let dir = test_support::create_tempdir();
        let file_path = dir.path().join("file.txt");
        fs::write(&file_path, b"content").unwrap();

        // Backdate the file so we can detect if touch_up_dirs changes it.
        let past = FileTime::from_unix_time(1_500_000_000, 0);
        test_support::file_times::set_file_mtime(&file_path, past).unwrap();

        let mut file_entry = FileEntry::new_file("file.txt".into(), 7, 0o644);
        file_entry.set_mtime(1_577_836_800, 0);

        let hs = handshake();
        let config = config_with_times(true);
        let mut ctx = ReceiverContext::new_for_test(&hs, config);
        ctx.file_list = vec![file_entry].into();

        ctx.touch_up_dirs(
            dir.path(),
            #[cfg(unix)]
            None,
            &mut crate::writer::ServerWriter::new_plain(Vec::new()),
            &crate::receiver::directory::FailedDirectories::new(),
        );

        let actual = test_support::file_times::mtime_of(&fs::metadata(&file_path).unwrap());
        assert_eq!(
            actual, past,
            "touch_up_dirs must not modify non-directory entries"
        );
    }

    #[cfg(unix)]
    fn config_with_keep_dirlinks(keep: bool) -> ServerConfig {
        ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-r".to_owned(),
            flags: ParsedServerFlags {
                keep_dirlinks: keep,
                recursive: true,
                ..ParsedServerFlags::default()
            },
            args: vec![OsString::from(".")],
            ..Default::default()
        }
    }

    /// Without `--keep-dirlinks`, a destination symlink standing where the
    /// source has a directory is a type conflict: upstream deletes it and
    /// creates a real directory (`generator.c:2276-2279`). The classifier must
    /// remove the symlink and report that a mkdir is needed.
    #[cfg(unix)]
    #[test]
    fn keep_dirlinks_off_replaces_dest_symlink_to_dir() {
        use std::os::unix::fs::symlink;

        let dir = test_support::create_tempdir();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        let link = dir.path().join("d");
        symlink(&target, &link).unwrap();

        let hs = handshake();
        let ctx = ReceiverContext::new_for_test(&hs, config_with_keep_dirlinks(false));

        let decision = ctx
            .classify_dir_destination(
                &mut crate::writer::ServerWriter::new_plain(Vec::new()),
                &link,
                #[cfg(unix)]
                None,
                dir.path(),
                std::path::Path::new("d"),
            )
            .expect("classify succeeds");
        assert_eq!(
            decision,
            super::DirDestination::ReplacedNonDirectory,
            "without -K the conflicting dest symlink must be replaced"
        );
        assert!(decision.needs_mkdir(), "a real directory must be created");
        assert!(
            fs::symlink_metadata(&link).is_err(),
            "the conflicting symlink must have been removed"
        );
    }

    /// With `--keep-dirlinks`, a destination symlink resolving to a directory is
    /// followed rather than replaced (`generator.c:2153`): the classifier keeps
    /// the symlink in place and reports no mkdir is needed.
    #[cfg(unix)]
    #[test]
    fn keep_dirlinks_on_follows_dest_symlink_to_dir() {
        use std::os::unix::fs::symlink;

        let dir = test_support::create_tempdir();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        let link = dir.path().join("d");
        symlink(&target, &link).unwrap();

        let hs = handshake();
        let ctx = ReceiverContext::new_for_test(&hs, config_with_keep_dirlinks(true));

        let decision = ctx
            .classify_dir_destination(
                &mut crate::writer::ServerWriter::new_plain(Vec::new()),
                &link,
                #[cfg(unix)]
                None,
                dir.path(),
                std::path::Path::new("d"),
            )
            .expect("classify succeeds");
        assert_eq!(
            decision,
            super::DirDestination::Existing,
            "with -K a dest symlink-to-directory is followed, not replaced"
        );
        assert!(
            !decision.needs_mkdir(),
            "no mkdir when following the symlink"
        );
        let md = fs::symlink_metadata(&link).unwrap();
        assert!(
            md.file_type().is_symlink(),
            "the dest symlink must be preserved under -K"
        );
    }

    /// A destination symlink that resolves to a non-directory (a file) is a
    /// type conflict even under `--keep-dirlinks`: `keep_dirlinks` follows only
    /// symlinks-to-directories, so the symlink is replaced.
    #[cfg(unix)]
    #[test]
    fn keep_dirlinks_on_replaces_symlink_to_non_dir() {
        use std::os::unix::fs::symlink;

        let dir = test_support::create_tempdir();
        let target = dir.path().join("target.txt");
        fs::write(&target, b"file").unwrap();
        let link = dir.path().join("d");
        symlink(&target, &link).unwrap();

        let hs = handshake();
        let ctx = ReceiverContext::new_for_test(&hs, config_with_keep_dirlinks(true));

        let decision = ctx
            .classify_dir_destination(
                &mut crate::writer::ServerWriter::new_plain(Vec::new()),
                &link,
                #[cfg(unix)]
                None,
                dir.path(),
                std::path::Path::new("d"),
            )
            .expect("classify succeeds");
        assert_eq!(
            decision,
            super::DirDestination::ReplacedNonDirectory,
            "-K follows only symlinks-to-directories; a symlink-to-file is replaced"
        );
        assert!(
            fs::symlink_metadata(&link).is_err(),
            "the symlink-to-file conflict must have been removed"
        );
    }

    /// A regular file where a directory must go is not a directory to reuse:
    /// upstream hands every non-directory to `delete_item(..., DEL_FOR_DIR)`
    /// (`generator.c:2275-2279`). Reusing it stamped the directory's attributes
    /// on the file and failed every entry below it with `ENOTDIR`.
    #[test]
    fn a_regular_file_in_the_way_is_cleared_for_the_directory() {
        let dir = test_support::create_tempdir();
        let obstacle = dir.path().join("d");
        fs::write(&obstacle, b"not a directory").unwrap();

        let hs = handshake();
        let ctx = ReceiverContext::new_for_test(&hs, config_with_times(false));

        let decision = ctx
            .classify_dir_destination(
                &mut crate::writer::ServerWriter::new_plain(Vec::new()),
                &obstacle,
                #[cfg(unix)]
                None,
                dir.path(),
                std::path::Path::new("d"),
            )
            .expect("classify succeeds");
        assert_eq!(decision, super::DirDestination::ReplacedNonDirectory);
        assert!(decision.needs_mkdir(), "a real directory must be created");
        assert!(
            fs::symlink_metadata(&obstacle).is_err(),
            "the file in the way must have been removed"
        );
    }
}
