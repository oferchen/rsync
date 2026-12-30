//! Classification and reporting of a failed `--delete` removal.
//!
//! Every delete arm - the parallel scan, the capped serial executor, the
//! `--delete-delay` replay and the obstacle removal - reports a removal that
//! failed through [`ReceiverContext::report_delete_failure`], so each prints
//! exactly what upstream's `delete_item()` prints for the same errno.
//!
//! # Upstream Reference
//!
//! - `delete.c:320-345` - `delete_item()` names the failing step `rmdir`,
//!   `make_backup` or `unlink`.
//! - `delete.c:369-378` - `ENOTEMPTY` on a directory is a `FINFO` notice,
//!   `ENOENT` counts as success, and every other errno is
//!   `rsyserr(FERROR_XFER, errno, "delete_file: %s(%s) failed", what, fbuf)`.

use std::io;
use std::path::{Path, PathBuf};

use crate::receiver::ReceiverContext;

/// The removal step that failed, named as `delete_item()` names it.
///
/// upstream: delete.c:320-345 - `what = "rmdir"`, `"make_backup"` or
/// `"unlink"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::receiver) enum DeleteStep {
    /// Removing an emptied directory.
    Rmdir,
    /// Moving a victim into the backup area under `--backup`.
    MakeBackup,
    /// Unlinking a non-directory.
    Unlink,
}

impl DeleteStep {
    /// The word upstream puts before the name in its `delete_file:` line.
    const fn what(self) -> &'static str {
        match self {
            Self::Rmdir => "rmdir",
            Self::MakeBackup => "make_backup",
            Self::Unlink => "unlink",
        }
    }
}

/// A removal that returned an error, with the step that returned it.
#[derive(Debug)]
pub(in crate::receiver) struct DeleteFailure {
    /// The step that failed.
    pub(in crate::receiver) step: DeleteStep,
    /// The error that step returned.
    pub(in crate::receiver) error: io::Error,
}

impl DeleteFailure {
    /// Tags `error` with the step that returned it.
    pub(in crate::receiver) const fn new(step: DeleteStep, error: io::Error) -> Self {
        Self { step, error }
    }
}

impl From<DeleteFailure> for io::Error {
    fn from(failure: DeleteFailure) -> Self {
        failure.error
    }
}

/// What a failed removal means for the delete pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::receiver) enum DeleteVerdict {
    /// The entry was already gone: upstream counts `ENOENT` as success.
    Vanished,
    /// A directory still holds entries; reported at `FINFO` and kept.
    NotEmpty,
    /// Any other errno; reported at `FERROR_XFER`, which makes the run
    /// exit `RERR_PARTIAL` (23).
    Failed,
}

/// A notice the delete pass owes the user for a directory it walked.
///
/// The parallel phases cannot reach the writer, so they record these in walk
/// order and the pass prints them afterwards.
#[derive(Debug)]
pub(in crate::receiver) enum DeleteNotice {
    /// A directory that could not be listed.
    ListFailed {
        /// Absolute path of the directory.
        path: PathBuf,
        /// The error the listing returned.
        error: io::Error,
    },
    /// An entry that could not be stat'ed and so is left alone.
    StatFailed {
        /// Absolute path of the entry.
        path: PathBuf,
        /// The error the `lstat` returned.
        error: io::Error,
    },
}

impl DeleteNotice {
    /// The notice for a listing of `path` that failed with `error`, or `None`
    /// when the directory is simply gone.
    ///
    /// upstream: flist.c:2453-2458 - `send_directory()` returns quietly on
    /// `ENOENT` (`get_dirlist()` passes no `FLAG_PERHAPS_DIR`).
    pub(in crate::receiver) fn list_failed(path: &Path, error: io::Error) -> Option<Self> {
        (error.kind() != io::ErrorKind::NotFound).then(|| Self::ListFailed {
            path: path.to_path_buf(),
            error,
        })
    }

    /// The notice for an entry at `path` whose `lstat` failed with `error`, or
    /// `None` when the entry is simply gone.
    ///
    /// upstream: flist.c:1755-1758 `make_file()`.
    pub(in crate::receiver) fn stat_failed(path: &Path, error: io::Error) -> Option<Self> {
        (error.kind() != io::ErrorKind::NotFound).then(|| Self::StatFailed {
            path: path.to_path_buf(),
            error,
        })
    }
}

/// Classifies `failure` the way `delete_item()` does.
///
/// A backup's `ENOENT` can name the backup side, and then the victim is still
/// there: it is a failure. `remove_file_victim` reports a victim that vanished
/// during its backup as [`DeleteStep::Unlink`].
///
/// upstream: delete.c:368-379 and :330-334 `delete_item_with_stat()`
/// - "ENOENT can name the backup path rather than the original."
pub(in crate::receiver) fn classify(failure: &DeleteFailure) -> DeleteVerdict {
    if failure.error.kind() == io::ErrorKind::NotFound && failure.step != DeleteStep::MakeBackup {
        DeleteVerdict::Vanished
    } else if failure.step == DeleteStep::Rmdir && super::obstacle::is_not_empty(&failure.error) {
        DeleteVerdict::NotEmpty
    } else {
        DeleteVerdict::Failed
    }
}

/// Renders a deletion-root-relative name as upstream prints `fbuf`.
fn display_name(rel: &Path) -> String {
    rel.display().to_string().replace('\\', "/")
}

impl ReceiverContext {
    /// Reports a removal that failed, as `delete_item()` reports it, and
    /// returns the verdict.
    ///
    /// The `FERROR_XFER` line sets `got_xfer_error`, so a failed removal can
    /// never end in exit 0. A failed write of the notice itself is ignored:
    /// the delete pass goes on to the next entry either way, as upstream's
    /// does.
    ///
    /// # Upstream Reference
    ///
    /// - `delete.c:369-372` - `cannot delete non-empty directory: %s` at `FINFO`
    /// - `delete.c:373-376` - `delete_file: %s(%s) failed` at `FERROR_XFER`
    /// - `log.c:586-587` - `FERROR_XFER` sets `got_xfer_error`
    pub(in crate::receiver) fn report_delete_failure<W>(
        &self,
        writer: &mut W,
        rel: &Path,
        failure: &DeleteFailure,
    ) -> DeleteVerdict
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let verdict = classify(failure);
        match verdict {
            DeleteVerdict::Vanished => {}
            DeleteVerdict::NotEmpty => self.report_non_empty_dir(writer, rel),
            DeleteVerdict::Failed => {
                if let Some(line) = self.backup_collision_line(&failure.error) {
                    let _ = self.emit_error_xfer_line(writer, line);
                }
                if let Some(line) = self.failed_backup_copy_line(&failure.error) {
                    let _ = self.emit_error_line(writer, &line);
                }
                let _ = self.emit_generator_error_xfer(
                    writer,
                    &format!(
                        "delete_file: {}({}) failed",
                        failure.step.what(),
                        display_name(rel)
                    ),
                    &failure.error,
                );
            }
        }
        verdict
    }

    /// The line for a backup refused because its name is both a directory and
    /// a suffixed backup; `None` for any other error.
    ///
    /// upstream: rsync 3.5.3 backup.c `backup_suffix_collision()` -
    /// `rprintf(FERROR_XFER, ...)`, printed before the caller's own line.
    pub(in crate::receiver) fn backup_collision_line(&self, error: &io::Error) -> Option<String> {
        use crate::temp_guard::{CommitOp, commit_op_failure};

        let (op @ CommitOp::BackupCollision, path) = commit_op_failure(error)? else {
            return None;
        };
        op.failure_line(&self.full_fname(path, None), None, "", None)
            .map(|line| line + "\n")
    }

    /// The line for a file that could not be copied to its backup; `None` for any
    /// other error.
    ///
    /// upstream: rsync 3.5.3 backup.c `make_backup_inner()` - `rsyserr(FERROR,
    /// errno, "keep_backup failed: ...")`, printed before the caller's own line.
    fn failed_backup_copy_line(&self, error: &io::Error) -> Option<String> {
        use crate::temp_guard::{CommitOp, commit_op_destination, commit_op_failure};

        let (op @ CommitOp::BackupCopy, path) = commit_op_failure(error)? else {
            return None;
        };
        op.failure_line(
            &self.full_fname(path, None),
            commit_op_destination(error),
            &logging::upstream_errno_text(error),
            None,
        )
        .map(|line| line + "\n")
    }

    /// Prints `notices` in order and returns the `io_error` bits they raise.
    ///
    /// A failed listing is an `FERROR_XFER` line, so the run exits 23, and
    /// raises IOERR_GENERAL, which stops every later directory's deletions
    /// unless `--ignore-errors` is given.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2461-2462` - `io_error |= IOERR_GENERAL; rsyserr(FERROR_XFER,
    ///   errno, "opendir %s failed", full_fname(fbuf))`
    /// - `flist.c:1755-1758` - the same for `readlink_stat(%s) failed`
    /// - `delete.c:260-262` - `cannot delete non-empty directory: %s`
    pub(in crate::receiver) fn report_delete_notices<W>(
        &self,
        writer: &mut W,
        dest_dir: &Path,
        notices: Vec<DeleteNotice>,
    ) -> i32
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        use crate::generator::io_error_flags::IOERR_GENERAL;

        let mut bits = 0;
        for notice in notices {
            match notice {
                DeleteNotice::ListFailed { path, error } => {
                    bits |= IOERR_GENERAL;
                    let _ = self.emit_generator_error_xfer(
                        writer,
                        &format!(
                            "opendir {} failed",
                            self.full_fname_in_dest(dest_dir, &path)
                        ),
                        &error,
                    );
                }
                DeleteNotice::StatFailed { path, error } => {
                    bits |= IOERR_GENERAL;
                    let _ = self.emit_generator_error_xfer(
                        writer,
                        &format!(
                            "readlink_stat({}) failed",
                            self.full_fname_in_dest(dest_dir, &path)
                        ),
                        &error,
                    );
                }
            }
        }
        self.delete_io_error.set(self.delete_io_error.get() | bits);
        bits
    }

    /// Prints the notice for a directory the delete pass had to keep.
    ///
    /// upstream: delete.c:260-262 and :369-372 - `rprintf(FINFO, "cannot
    /// delete non-empty directory: %s\n", ...)`.
    pub(in crate::receiver) fn report_non_empty_dir<W>(&self, writer: &mut W, rel: &Path)
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let _ = self.emit_info_line(
            writer,
            &format!("cannot delete non-empty directory: {}\n", display_name(rel)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn failure(step: DeleteStep, errno: i32) -> DeleteFailure {
        DeleteFailure::new(step, io::Error::from_raw_os_error(errno))
    }

    /// A backup directory that is gone must not count as a deleted file: the
    /// file is still there, and the run has to say so with exit 23.
    ///
    /// upstream: rsync 3.5.3 delete.c `delete_item_with_stat()`.
    #[test]
    fn a_missing_backup_side_is_a_failure() {
        assert_eq!(
            classify(&DeleteFailure::new(
                DeleteStep::MakeBackup,
                io::Error::from(io::ErrorKind::NotFound)
            )),
            DeleteVerdict::Failed
        );
    }

    /// upstream: delete.c:377-378 - a victim that vanished before the
    /// removal is a success.
    #[test]
    fn a_vanished_victim_is_not_a_failure() {
        for step in [DeleteStep::Rmdir, DeleteStep::Unlink] {
            assert_eq!(
                classify(&DeleteFailure::new(
                    step,
                    io::Error::from(io::ErrorKind::NotFound)
                )),
                DeleteVerdict::Vanished
            );
        }
    }

    /// upstream: delete.c:369 - only a directory's `ENOTEMPTY` is the
    /// non-empty notice; the same errno from any other step is a failure.
    #[cfg(unix)]
    #[test]
    fn only_a_directory_is_reported_as_non_empty() {
        assert_eq!(
            classify(&failure(DeleteStep::Rmdir, fast_io::errno::ENOTEMPTY)),
            DeleteVerdict::NotEmpty
        );
        assert_eq!(
            classify(&failure(DeleteStep::Unlink, fast_io::errno::ENOTEMPTY)),
            DeleteVerdict::Failed
        );
    }

    /// upstream: delete.c:373-376 - every other errno is a failure that
    /// lifts the exit code, including the confinement refusals.
    #[cfg(unix)]
    #[test]
    fn every_other_errno_is_a_failure() {
        for errno in [
            fast_io::errno::EACCES,
            fast_io::errno::EPERM,
            fast_io::errno::EBUSY,
            fast_io::errno::ELOOP,
            fast_io::errno::ENOTDIR,
        ] {
            assert_eq!(
                classify(&failure(DeleteStep::Unlink, errno)),
                DeleteVerdict::Failed,
                "errno {errno}"
            );
        }
    }

    #[cfg(unix)]
    /// Records each frame a server receiver sends, with its channel.
    #[derive(Default)]
    struct FrameCapture(Vec<(&'static str, String)>);

    #[cfg(unix)]
    impl std::io::Write for FrameCapture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    impl crate::writer::MsgInfoSender for FrameCapture {
        fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
            self.0
                .push(("FINFO", String::from_utf8_lossy(data).into_owned()));
            Ok(())
        }
        fn send_msg_error(&mut self, data: &[u8]) -> io::Result<()> {
            self.0
                .push(("FERROR", String::from_utf8_lossy(data).into_owned()));
            Ok(())
        }
        fn send_msg_error_xfer(&mut self, data: &[u8]) -> io::Result<()> {
            self.0
                .push(("FERROR_XFER", String::from_utf8_lossy(data).into_owned()));
            Ok(())
        }
    }

    #[cfg(unix)]
    fn server_receiver() -> ReceiverContext {
        let handshake = crate::handshake::HandshakeResult {
            protocol: protocol::ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let config = crate::config::ServerConfig {
            role: crate::role::ServerRole::Receiver,
            protocol: protocol::ProtocolVersion::try_from(32u8).unwrap(),
            ..Default::default()
        };
        ReceiverContext::new_for_test(&handshake, config)
    }

    /// The three outcomes go out on upstream's channels, and only the real
    /// failure lifts the exit code: a server receiver relays the FERROR_XFER
    /// line and still records `got_xfer_error` locally (log.c:586-587), so a
    /// failed delete can never end in exit 0.
    #[cfg(unix)]
    #[test]
    fn the_reporter_writes_delete_items_lines_and_flags_only_a_failure() {
        let ctx = server_receiver();
        let mut writer = FrameCapture::default();

        let vanished =
            DeleteFailure::new(DeleteStep::Unlink, io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(
            ctx.report_delete_failure(&mut writer, Path::new("gone"), &vanished),
            DeleteVerdict::Vanished
        );
        assert!(writer.0.is_empty(), "a vanished victim prints nothing");

        let kept = failure(DeleteStep::Rmdir, fast_io::errno::ENOTEMPTY);
        assert_eq!(
            ctx.report_delete_failure(&mut writer, Path::new("history"), &kept),
            DeleteVerdict::NotEmpty
        );
        assert!(
            !ctx.got_xfer_error.get(),
            "the non-empty notice is FINFO and must not lift the exit code"
        );

        let busy = failure(DeleteStep::Rmdir, fast_io::errno::EBUSY);
        assert_eq!(
            ctx.report_delete_failure(&mut writer, Path::new("a/mnt"), &busy),
            DeleteVerdict::Failed
        );
        let refused = failure(DeleteStep::MakeBackup, fast_io::errno::EACCES);
        ctx.report_delete_failure(&mut writer, Path::new("a/f"), &refused);

        assert_eq!(
            writer.0,
            [
                (
                    "FINFO",
                    "cannot delete non-empty directory: history\n".to_owned()
                ),
                (
                    "FERROR_XFER",
                    format!(
                        "rsync: [generator] delete_file: rmdir(a/mnt) failed: {}\n",
                        logging::upstream_errno_text(&busy.error)
                    ),
                ),
                (
                    "FERROR_XFER",
                    format!(
                        "rsync: [generator] delete_file: make_backup(a/f) failed: {}\n",
                        logging::upstream_errno_text(&refused.error)
                    ),
                ),
            ]
        );
        assert!(
            ctx.got_xfer_error.get(),
            "a failed removal must make the run exit RERR_PARTIAL (23)"
        );
    }

    /// A refused backup name is told in upstream's two lines, both of which
    /// lift the exit code.
    ///
    /// upstream: rsync 3.5.3 backup.c `backup_suffix_collision()`, then
    /// delete.c `delete_item_with_stat()` with the `EEXIST` it set.
    #[cfg(unix)]
    #[test]
    fn a_refused_backup_name_is_reported_before_the_failed_delete() {
        use crate::temp_guard::{CommitOp, attach_commit_op};

        let ctx = server_receiver();
        let mut writer = FrameCapture::default();
        let collision = DeleteFailure::new(
            DeleteStep::MakeBackup,
            attach_commit_op(
                CommitOp::BackupCollision,
                Path::new("/w/bak/a.d"),
                io::Error::from_raw_os_error(fast_io::errno::EEXIST),
            ),
        );

        ctx.report_delete_failure(&mut writer, Path::new("a"), &collision);

        assert_eq!(
            writer.0,
            [
                (
                    "FERROR_XFER",
                    "backup path \"/w/bak/a.d\" is both a directory and a suffixed backup name\n"
                        .to_owned()
                ),
                (
                    "FERROR_XFER",
                    "rsync: [generator] delete_file: make_backup(a) failed: File exists (17)\n"
                        .to_owned()
                ),
            ]
        );
        assert!(ctx.got_xfer_error.get());
    }

    /// A file whose copy to the backup failed is told in two lines as well: the
    /// first names the backup, the second says that the file was not deleted.
    ///
    /// upstream: rsync 3.5.3 backup.c `make_backup_inner()` at `FERROR`, then
    /// delete.c `delete_item_with_stat()` at `FERROR_XFER`.
    #[cfg(unix)]
    #[test]
    fn a_failed_backup_copy_is_reported_before_the_failed_delete() {
        use crate::temp_guard::{CommitOp, attach_commit_op_between};

        let ctx = server_receiver();
        let mut writer = FrameCapture::default();
        let full = DeleteFailure::new(
            DeleteStep::MakeBackup,
            attach_commit_op_between(
                CommitOp::BackupCopy,
                Path::new("/w/dest/a"),
                Some(Path::new("/w/bak/a")),
                io::Error::from_raw_os_error(fast_io::errno::EACCES),
            ),
        );

        ctx.report_delete_failure(&mut writer, Path::new("a"), &full);

        assert_eq!(
            writer.0,
            [
                (
                    "FERROR",
                    "rsync: [generator] keep_backup failed: \"/w/dest/a\" -> \"/w/bak/a\": \
                     Permission denied (13)\n"
                        .to_owned()
                ),
                (
                    "FERROR_XFER",
                    "rsync: [generator] delete_file: make_backup(a) failed: \
                     Permission denied (13)\n"
                        .to_owned()
                ),
            ]
        );
        assert!(ctx.got_xfer_error.get());
    }

    #[test]
    fn each_step_is_named_as_delete_item_names_it() {
        assert_eq!(DeleteStep::Rmdir.what(), "rmdir");
        assert_eq!(DeleteStep::MakeBackup.what(), "make_backup");
        assert_eq!(DeleteStep::Unlink.what(), "unlink");
    }
}
