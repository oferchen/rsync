//! The receiver's single decision site for an existing destination entry that
//! stands where a regular file, symlink, FIFO, socket, or device node has to
//! be written.
//!
//! Upstream makes this decision in exactly one place. `atomic_create()` sets
//! `dir_in_the_way` when the obstacle is a directory, which also forces
//! `skip_atomic`, so a directory obstacle reaches `delete_item()` whether or
//! not `--backup` is set - the `make_backup` arm is unreachable for it in
//! either mode. `delete_item()` then splits on the same test one level down:
//! the `rmdir` arm for a directory, the `make_backup`/`unlink` arm in the
//! `else`. Keeping both arms in one function here is what makes oc's structure
//! answer upstream's; deciding the directory case inside the backup path would
//! leave every `--backup`-off shape decided somewhere else.
//!
//! The regular-file arm reaches the same `delete_item()` from its own call
//! site rather than through `atomic_create()`: `generator.c:2610` removes a
//! destination that is not a regular file (nor a device under
//! `--write-devices`) before the delta is requested, then sets `statret = -1`
//! so everything below sees an absent destination. Writing through such an
//! obstacle - or renaming over it - is not the same operation: `--backup`
//! never sees it, and a directory is never cleared at all.
//!
//! # Upstream Reference
//!
//! - `generator.c:2595-2623` - the `DEL_FOR_FILE` removal ahead of a regular-file transfer
//! - `generator.c:2951` - `int skip_atomic, dir_in_the_way = del_for_flag && S_ISDIR(sxp->st.st_mode);`
//! - `generator.c:2953-2954` - `dir_in_the_way` forces `skip_atomic = 1`
//! - `generator.c:2959-2965` - `if (make_backups > 0 && !dir_in_the_way) make_backup(...)`
//!   `else if (skip_atomic) delete_item(fname, sxp->st.st_mode, del_opts | del_for_flag)`
//! - `delete.c:313-321` - the `rmdir` arm for `S_ISDIR(mode)`
//! - `delete.c:322-347` - the `make_backup`/`unlink` arm in the `else`
//! - `delete.c:260-263` - `cannot delete non-empty directory: %s` at `FINFO`
//! - `delete.c:384-397` - `could not make way for %s %s: %s` at `FERROR_XFER`
//!
//! # `DEL_RECURSE`
//!
//! `generator.c:1995` and `generator.c:2963` both compute `int del_opts =
//! delete_mode || force_delete ? DEL_RECURSE : 0`, so under `--delete` or
//! `--force` upstream removes a POPULATED directory obstacle recursively and
//! completes at exit 0. Measured against 3.5.1 over a real `--server` child:
//! `--force`, `--delete`, and both together each give `rc=0` with the symlink
//! in place and `deleting obstacle/occupant` on the wire, while the bare run
//! refuses at 23.
//!
//! Both terms reach `ReceiverContext` now: `--delete` as `flags.delete` and
//! `--force` as `flags.force`, the latter decoded from the long arg
//! `server_options()` emits (`options.c:3584-3585`) and bridged onto the local
//! receiver on a pull. Neither term recurses on its own - the recursion lives
//! in one place, `clear_obstacle_dir_contents`, which is the delete pass's own
//! per-entry walk, so a nested mount point, `--max-delete`, and `--backup`
//! behave the same whichever caller peeled the directory.

#[cfg(any(unix, windows))]
use std::io;
#[cfg(any(unix, windows))]
use std::path::Path;

#[cfg(any(unix, windows))]
use super::delete_failure::{DeleteFailure, DeleteStep, DeleteVerdict};
#[cfg(any(unix, windows))]
use crate::receiver::ReceiverContext;

/// The kind of item the receiver is clearing the way for.
///
/// Names the `DEL_FOR_*` flag upstream ORs into `delete_item`'s flags, which
/// selects the noun in the `could not make way for new %s: %s` diagnostic.
/// Upstream picks it from the *new* entry's type, not the obstacle's
/// (`generator.c:2485-2491`).
///
/// # Upstream Reference
///
/// - `delete.c:386-393` - the `DEL_MAKE_ROOM` switch that picks the noun
#[cfg(any(unix, windows))]
#[derive(Clone, Copy)]
pub(in crate::receiver) enum MakeWayFor {
    /// upstream `DEL_FOR_FILE` - `"regular file"`.
    File,
    /// upstream `DEL_FOR_DIR` - `"directory"`.
    Directory,
    /// upstream `DEL_FOR_SYMLINK` - `"symlink"`.
    Symlink,
    /// upstream `DEL_FOR_DEVICE` - `"device file"`.
    ///
    /// Unix only: `create_specials` is the sole constructor and Windows has
    /// no `mknod` path, so on Windows this variant is unconstructible and
    /// `-D warnings` rejects it as dead code.
    #[cfg(unix)]
    Device,
    /// upstream `DEL_FOR_SPECIAL` - `"special file"`.
    ///
    /// Unix only, for the same reason as [`Self::Device`].
    #[cfg(unix)]
    Special,
}

#[cfg(any(unix, windows))]
impl MakeWayFor {
    /// upstream: `delete.c:387-391` - the `desc` assigned per `DEL_FOR_*`.
    const fn description(self) -> &'static str {
        match self {
            Self::File => "regular file",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            #[cfg(unix)]
            Self::Device => "device file",
            #[cfg(unix)]
            Self::Special => "special file",
        }
    }
}

/// Reports whether `error` is the kernel's "directory is not empty" refusal.
///
/// Linux and the BSDs disagree on the errno `rmdir(2)` raises for a populated
/// directory, and upstream tests only `ENOTEMPTY` because its own `rmdir` path
/// never sees the BSD spelling. Accepting both keeps the diagnostic identical
/// across the platforms oc builds for.
///
/// upstream: `delete.c:369-372` - `if (S_ISDIR(mode) && errno == ENOTEMPTY)`
#[cfg(unix)]
pub(super) fn is_not_empty(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(fast_io::errno::ENOTEMPTY | fast_io::errno::EEXIST)
    )
}

/// `rmdir` of a directory with contents, in Windows' numbering.
#[cfg(windows)]
pub(super) const ERROR_DIR_NOT_EMPTY: i32 = 145;

/// Windows reports a populated directory as `ERROR_DIR_NOT_EMPTY`, which `std`
/// surfaces as a raw OS error rather than a named `io::ErrorKind`.
#[cfg(windows)]
pub(super) fn is_not_empty(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_DIR_NOT_EMPTY)
}

#[cfg(any(unix, windows))]
impl ReceiverContext {
    /// Clears whatever stands at `existing` so a fresh entry can be written
    /// there, reporting any refusal the way upstream reports it.
    ///
    /// `Ok(())` means the path is free: it was already absent, it was removed,
    /// or it was moved into the backup area. `Err` means the entry must be
    /// skipped; the diagnostic has already been emitted, so the caller only has
    /// to `continue`.
    ///
    /// The directory arm never consults `--backup`: upstream's `dir_in_the_way`
    /// excludes a directory obstacle from `make_backup` in both modes and sends
    /// it to `delete_item`'s `rmdir`, which clears an empty directory and
    /// refuses a populated one.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2951-2967` - `atomic_create()`'s `dir_in_the_way` split
    /// - `delete.c:294-348` - `delete_item()`'s `rmdir` and `make_backup` arms
    #[cfg(unix)]
    pub(in crate::receiver) fn make_way_for_replacement<W>(
        &self,
        writer: &mut W,
        existing: &Path,
        relative_path: &Path,
        dest_dir: &Path,
        sandbox: Option<&fast_io::DirSandbox>,
        make_way_for: MakeWayFor,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        // When the sandbox is plumbed and the destination parent is
        // the sandbox root the obstacle stat goes through
        // `fstatat(AT_SYMLINK_NOFOLLOW)`, so a TOCTOU symlink swap on
        // `existing` cannot redirect the probe to a different inode.
        let Ok(metadata) =
            fast_io::lstat_via_sandbox_or_fallback(sandbox, dest_dir, relative_path, existing)
        else {
            // upstream: delete.c:377-378 maps ENOENT to DR_SUCCESS and
            // backup.c:805-807 returns 3 for "no file to keep" - either way there is
            // nothing in the way to make way for.
            return Ok(());
        };

        if metadata.is_dir() {
            // upstream: generator.c:2951 - dir_in_the_way, so neither the
            // backup arm nor the atomic temp-and-rename applies.
            return self.rmdir_obstacle(
                writer,
                existing,
                relative_path,
                dest_dir,
                sandbox,
                make_way_for,
            );
        }

        // upstream: generator.c:2959 / delete.c:323-325 - the backup arm, which
        // the `is_dir` test above has already excluded a directory from.
        match self.backup_existing_before_replace(existing, relative_path, dest_dir, sandbox) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => return self.report_backup_failure(writer, relative_path, error),
        }

        // The obstacle unlink is anchored on the same sandbox dirfd
        // the stat above used, so a swap between the two cannot redirect the
        // syscall to an attacker-chosen parent.
        //
        // upstream: delete.c:345-346 - `what = "unlink"; ok = del_unlink(fbuf) == 0;`
        match fast_io::unlink_via_sandbox_or_fallback(
            sandbox,
            dest_dir,
            relative_path,
            existing,
            fast_io::UnlinkFlags::File,
        ) {
            Ok(()) => Ok(()),
            Err(error) => self.report_unlink_failure(writer, relative_path, make_way_for, error),
        }
    }

    /// Windows variant: no dirfd sandbox, so the probe and the removal are
    /// path-based, matching the Windows symlink-create path.
    #[cfg(windows)]
    pub(in crate::receiver) fn make_way_for_replacement<W>(
        &self,
        writer: &mut W,
        existing: &Path,
        relative_path: &Path,
        dest_dir: &Path,
        make_way_for: MakeWayFor,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let Ok(metadata) = std::fs::symlink_metadata(existing) else {
            return Ok(());
        };

        if metadata.is_dir() {
            return self.rmdir_obstacle(writer, existing, relative_path, dest_dir, make_way_for);
        }

        match self.backup_existing_before_replace(existing, relative_path, dest_dir) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => return self.report_backup_failure(writer, relative_path, error),
        }

        match std::fs::remove_file(existing) {
            Ok(()) => Ok(()),
            Err(error) => self.report_unlink_failure(writer, relative_path, make_way_for, error),
        }
    }

    /// [`Self::make_way_for_replacement`] for a regular file in a dry run:
    /// reports what the real run would and changes nothing. `false` means the
    /// file must be skipped, and the refusal has been printed.
    ///
    /// Upstream's `do_rmdir()` and `do_unlink()` succeed without acting in a
    /// dry run, so only a directory with contents can refuse here.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2595-2623` - `delete_item()` runs before the `do_xfers`
    ///   test, so a dry run skips the file as a real run does
    /// - `delete.c:294-306` - `delete_dir_contents()` answers for it
    pub(in crate::receiver) fn dry_run_makes_way<W>(
        &self,
        writer: &mut W,
        existing: &Path,
        relative_path: &Path,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    ) -> io::Result<bool>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        #[cfg(unix)]
        let found =
            fast_io::lstat_via_sandbox_or_fallback(sandbox, dest_dir, relative_path, existing);
        #[cfg(not(unix))]
        let found = std::fs::symlink_metadata(existing);
        if !found.is_ok_and(|meta| meta.is_dir()) {
            return Ok(true);
        }
        let emptied = if self.del_recurse() {
            self.clear_obstacle_dir_contents(
                dest_dir,
                relative_path,
                existing,
                #[cfg(unix)]
                sandbox,
                writer,
            )?
        } else {
            #[cfg(unix)]
            let mut listing = fast_io::read_dir_via_sandbox_or_fallback(
                sandbox,
                dest_dir,
                relative_path,
                existing,
                fast_io::SymlinkedDir::Refuse,
            )?;
            #[cfg(not(unix))]
            let mut listing = std::fs::read_dir(existing)?;
            listing.next().is_none()
        };
        if emptied {
            return Ok(true);
        }
        #[cfg(unix)]
        const NOT_EMPTY: i32 = fast_io::errno::ENOTEMPTY;
        #[cfg(not(unix))]
        const NOT_EMPTY: i32 = ERROR_DIR_NOT_EMPTY;
        let refusal = io::Error::from_raw_os_error(NOT_EMPTY);
        Ok(self
            .report_rmdir_failure(writer, relative_path, MakeWayFor::File, refusal)
            .is_ok())
    }

    /// Whether the directory obstacle may be emptied before it is removed.
    ///
    /// This is upstream's `del_opts` computation verbatim, and it is the whole
    /// difference between clearing a populated obstacle and refusing it: with
    /// `DEL_RECURSE` set `delete_item()` hands the flag to
    /// `delete_dir_contents()`, which removes the contents; without it the same
    /// call only probes emptiness and reports `DR_NOT_EMPTY`.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:1995` - `int del_opts = delete_mode || force_delete ? DEL_RECURSE : 0;`
    /// - `generator.c:2963` - the same expression inside `atomic_create()`
    /// - `delete.c:175-178` - `if (!(flags & DEL_RECURSE)) { ret = DR_NOT_EMPTY; goto done; }`
    pub(super) fn del_recurse(&self) -> bool {
        self.config.flags.delete || self.config.flags.force
    }

    /// The directory arm: empty the directory when `DEL_RECURSE` applies,
    /// `rmdir` it, and emit upstream's two-line refusal when it is still not
    /// empty.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:294-301` - `delete_dir_contents()` runs before the `rmdir`
    /// - `delete.c:313-321` - `what = "rmdir"; ok = do_rmdir_at(fbuf) == 0;`
    #[cfg(unix)]
    fn rmdir_obstacle<W>(
        &self,
        writer: &mut W,
        existing: &Path,
        relative_path: &Path,
        dest_dir: &Path,
        sandbox: Option<&fast_io::DirSandbox>,
        make_way_for: MakeWayFor,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        if self.del_recurse() {
            // upstream: delete.c:300-303 - a DR_NOT_EMPTY from
            // delete_dir_contents() jumps to check_ret without attempting the
            // rmdir. Here the rmdir below fails ENOTEMPTY instead and
            // report_rmdir_failure() emits the same two lines, so the emptiness
            // answer needs no branch of its own.
            let _emptied = self.clear_obstacle_dir_contents(
                dest_dir,
                relative_path,
                existing,
                sandbox,
                writer,
            )?;
        }
        match fast_io::unlink_via_sandbox_or_fallback(
            sandbox,
            dest_dir,
            relative_path,
            existing,
            fast_io::UnlinkFlags::Dir,
        ) {
            Ok(()) => Ok(()),
            Err(error) => self.report_rmdir_failure(writer, relative_path, make_way_for, error),
        }
    }

    /// Windows variant of [`Self::rmdir_obstacle`].
    #[cfg(windows)]
    fn rmdir_obstacle<W>(
        &self,
        writer: &mut W,
        existing: &Path,
        relative_path: &Path,
        dest_dir: &Path,
        make_way_for: MakeWayFor,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        if self.del_recurse() {
            // See the Unix arm: the rmdir below re-reports the emptiness.
            let _emptied =
                self.clear_obstacle_dir_contents(dest_dir, relative_path, existing, writer)?;
        }
        match std::fs::remove_dir(existing) {
            Ok(()) => Ok(()),
            Err(error) => self.report_rmdir_failure(writer, relative_path, make_way_for, error),
        }
    }

    /// Renders a failed `rmdir` the way `delete_item` does.
    ///
    /// A vanished directory is not a failure - upstream maps `ENOENT` to
    /// `DR_SUCCESS` and creates the replacement. A populated one gets the
    /// `FINFO` emptiness notice before the `FERROR_XFER` refusal; any other
    /// errno gets `delete_file: rmdir(...) failed` in its place.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:368-377` - the `ENOTEMPTY` / `rsyserr` / `ENOENT` split
    fn report_rmdir_failure<W>(
        &self,
        writer: &mut W,
        relative_path: &Path,
        make_way_for: MakeWayFor,
        error: io::Error,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        // upstream: delete.c:260-263 - the emptiness notice is FINFO and
        // leaves the exit code alone; the make-way line that follows is what
        // lifts it to RERR_PARTIAL.
        let failure = DeleteFailure::new(DeleteStep::Rmdir, error);
        if self.report_delete_failure(writer, relative_path, &failure) == DeleteVerdict::Vanished {
            return Ok(());
        }
        self.report_make_way_failure(writer, relative_path, make_way_for, failure.error)
    }

    /// Renders a failed obstacle `unlink` the way `delete_item` does.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:373-375` - `rsyserr(FERROR_XFER, errno, "delete_file: %s(%s) failed", ...)`
    fn report_unlink_failure<W>(
        &self,
        writer: &mut W,
        relative_path: &Path,
        make_way_for: MakeWayFor,
        error: io::Error,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let failure = DeleteFailure::new(DeleteStep::Unlink, error);
        if self.report_delete_failure(writer, relative_path, &failure) == DeleteVerdict::Vanished {
            return Ok(());
        }
        self.report_make_way_failure(writer, relative_path, make_way_for, failure.error)
    }

    /// Emits `could not make way for new %s: %s` and returns the error so the
    /// caller skips the entry.
    ///
    /// The line is `FERROR_XFER`, which sets the peer's `got_xfer_error` and so
    /// lifts a zero exit to `RERR_PARTIAL` (23). Reporting the same event at a
    /// verbosity-gated `debug_log!` instead would leave the run exiting 0 with
    /// the obstacle still standing.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:381-397` - the `DEL_MAKE_ROOM` block reached via `check_ret`
    /// - `log.c:606-607` - `case FERROR_XFER: got_xfer_error = 1;`
    /// - `cleanup.c:236-237` - `got_xfer_error` lifts a zero exit to `RERR_PARTIAL`
    fn report_make_way_failure<W>(
        &self,
        writer: &mut W,
        relative_path: &Path,
        make_way_for: MakeWayFor,
        error: io::Error,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        // upstream: delete.c:394 prints the name's raw bytes; `display()` would
        // replace a non-UTF-8 byte with U+FFFD.
        let mut line = format!(
            "could not make way for new {}: ",
            make_way_for.description()
        )
        .into_bytes();
        line.extend_from_slice(relative_path.as_os_str().as_encoded_bytes());
        line.push(b'\n');
        let _ = self.emit_error_xfer_line(writer, line);
        Err(error)
    }

    /// Reports a backup mechanism that could not preserve the obstacle.
    ///
    /// Upstream is loud here and skips the entry: every `return 0` path in
    /// `make_backup_inner()` has already called `rsyserr` (or `copy_valid_path`
    /// has), and `atomic_create` then returns 0 without creating the
    /// replacement. `FERROR` rather than `FERROR_XFER` matches upstream, which
    /// leaves `got_xfer_error` clear on this arm.
    ///
    /// # Upstream Reference
    ///
    /// - `backup.c:945-946` - `rsyserr(FERROR, errno, "keep_backup failed: %s -> \"%s\"", ...)`
    /// - `generator.c:2960-2961` - `if (!make_backup(fname, skip_atomic)) return 0;`
    fn report_backup_failure<W>(
        &self,
        writer: &mut W,
        relative_path: &Path,
        error: io::Error,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        if let Some(line) = self.backup_collision_line(&error) {
            let _ = self.emit_error_xfer_line(writer, line);
            return Err(error);
        }
        // `place_report_and_clear` attaches the backup destination it chose, so
        // both operands upstream prints are available here. The line is built by
        // the shared owner the commit path also uses, so the two receiver paths
        // that can fail a backup cannot drift apart.
        let line = format!(
            "{}\n",
            crate::pipeline::receiver::keep_backup_failed_line(
                &relative_path.display().to_string(),
                &error,
                &logging::upstream_errno_text(&error),
            )
        );
        let _ = self.emit_error_line(writer, &line);
        Err(error)
    }
}
