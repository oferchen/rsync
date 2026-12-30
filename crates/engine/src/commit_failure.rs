//! The commit-path operation a receiver failure came from, and how upstream
//! answers it.
//!
//! Upstream's receiver reports each failed stage in its own words and decides
//! by stage, never by errno, whether the file is skipped or the run ends. Both
//! of oc's receivers - the network one in `transfer` and the local-copy
//! executor here - tag the failing [`io::Error`] at its raising site and share
//! [`CommitDisposition`] to make that decision.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use protocol::MessageCode;

/// Which commit-path operation raised a failure, so the receiver's diagnostic
/// names that operation instead of labelling every failure `mkstemp`.
///
/// Upstream emits one message per site, each naming its own operation:
/// `mkstemp %s failed` (`receiver.c:486-487`),
/// `open %s failed` (`receiver.c:1386-1388`),
/// `rename %s -> "%s"` and `copy %s -> "%s"` (`rsync.c:1000-1002`),
/// `keep_backup failed: %s -> "%s"` (`backup.c:945-946`),
/// `close failed on %s` (`receiver.c:1455-1456`),
/// `write failed on %s` (`receiver.c:690-692`),
/// `fsync failed on %s` (`receiver.c:714-716`),
/// `lseek of %s returned %s, not %s` (`receiver.c:572-575`) and
/// `Unable to create partial-dir for %s -- discarding %s.`
/// (`receiver.c:1479-1483`). oc runs
/// these stages behind one `Result`, so the operation identity has to ride on
/// the error to survive the trip back to the reporting thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitOp {
    /// Creating the `.name.XXXXXX` temp file.
    Mkstemp,
    /// Opening the destination itself for an in-place or device write. The
    /// operand is the destination (upstream's `fnametmp` is `fname` there).
    Open,
    /// Moving the pre-image aside under `--backup`.
    Backup,
    /// Copying an entry that is about to be deleted to a backup area on another
    /// filesystem. The operand is that entry and the destination its backup. It has
    /// the words of [`Self::Backup`] with the generator's role, and a deletion
    /// prints its own line after them.
    BackupCopy,
    /// Creating the `--backup-dir` itself, the first time a file is backed
    /// up. The operand is the backup directory. Upstream prints nothing for
    /// it: `get_backup_name()` returns NULL when `make_path()` fails
    /// (`backup.c:498-500`) and `finish_transfer()` ends the run
    /// on its exit line alone (`rsync.c:956-959`).
    BackupDir,
    /// Creating a directory below the `--backup-dir`. The operand and the
    /// destination are that directory; upstream prints it as it holds it,
    /// without `full_fname()` (rsync 3.5.3 backup.c `copy_valid_path()`).
    BackupMkdir,
    /// Refusing a backup because its name, or the name of a directory above
    /// it, is wanted both for a directory and for a suffixed backup file:
    /// `--backup-dir=bak --suffix=.d` sends `a` and `a.d/x` to `bak/a.d`.
    /// Removing what has the name would lose a backup. The operand is that
    /// name (rsync 3.5.3 backup.c `backup_suffix_collision()`).
    BackupCollision,
    /// Renaming the finished temp file onto its destination. The operand is
    /// the temp file and the destination is the rename target.
    Rename,
    /// Copying the finished temp file onto its destination because the rename
    /// crossed devices. Same operands as [`Self::Rename`].
    Copy,
    /// Closing the received file, where a filesystem that defers write-back
    /// reports a failed write. The operand is the file that was written: the
    /// temp file, or the destination itself for an in-place update.
    Close,
    /// Creating the `--partial-dir` (or `--delay-updates`' `.~tmp~`) a
    /// completed file is staged into. The operand is that directory and the
    /// destination is the file's final path.
    PartialDir,
    /// Writing received data: a literal, a flush of the write buffer, the
    /// sparse tail, or the in-place skip of a matched block. The operand is
    /// the destination name, which upstream reports even when the bytes went
    /// to a temp file (`receiver.c:690-692`). An in-place skip
    /// whose seek failed also carries the offset it sought from, for the
    /// `lseek returned` line `skip_matched()` prints first
    /// (`fileio.c:325-328`).
    Write,
    /// Syncing the received file under `--fsync`. The operand is the
    /// destination name (`receiver.c:714-716`).
    Fsync,
    /// Seeking to the `--append` offset before the received tail is written.
    /// The operand is the destination name and the offset is the one sought
    /// (`receiver.c:572-575`).
    Seek,
}

impl CommitOp {
    /// Renders upstream's diagnostic for a failure of this operation, or
    /// `None` for [`Self::BackupDir`], which upstream fails without a message.
    ///
    /// `name` is the operand already rendered the way `full_fname()` does
    /// (quoted, with any daemon-module suffix); `target` is the second path
    /// the two-operand forms print - the rename/copy destination relative to
    /// the receiver's root, or the backup name. `reason` is the errno text.
    /// `offset` is the position a failed [`Self::Seek`] sought
    /// ([`commit_op_offset`]).
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:486-487` - `mkstemp %s failed`.
    /// - `receiver.c:1387-1388` - `open %s failed`.
    /// - `rsync.c:1000-1002` - `"%s %s -> \"%s\""` with `copy` or `rename`.
    /// - `backup.c:945-946` - `keep_backup failed: %s -> "%s"`.
    /// - `receiver.c:1455-1456` - `close failed on %s`.
    /// - `receiver.c:691` - `write failed on %s`.
    /// - `receiver.c:715` - `fsync failed on %s`.
    /// - `receiver.c:573-574` - `lseek of %s returned %s, not %s`, with
    ///   `big_num()` of the failed lseek's -1, then the offset sought.
    /// - rsync 3.5.3 backup.c `copy_valid_path()` - `backup mkdir %s failed`.
    /// - rsync 3.5.3 receiver.c `recv_files()` - `Unable to create partial-dir
    ///   for %s -- discarding %s.`, an `rprintf(FERROR_XFER)` naming the file by its
    ///   transfer name (`target`) with no errno. oc stages only a completed
    ///   file, the `--delay-updates` arm, so the second `%s` is always
    ///   `completed file`.
    /// - rsync 3.5.3 backup.c `backup_suffix_collision()` - `backup path %s is
    ///   both a directory and a suffixed backup name`, a plain
    ///   `rprintf(FERROR_XFER)` with no role and no errno.
    #[must_use]
    pub fn failure_line(
        self,
        name: &str,
        target: Option<&Path>,
        reason: &str,
        offset: Option<u64>,
    ) -> Option<String> {
        let target = target.map(|path| fast_io::plain_path(path).display().to_string());
        let line = match (self, target) {
            (Self::Mkstemp, _) => format!("rsync: [receiver] mkstemp {name} failed: {reason}"),
            (Self::Open, _) => format!("rsync: [receiver] open {name} failed: {reason}"),
            (Self::Close, _) => format!("rsync: [receiver] close failed on {name}: {reason}"),
            (Self::Write, _) => format!("rsync: [receiver] write failed on {name}: {reason}"),
            (Self::Fsync, _) => format!("rsync: [receiver] fsync failed on {name}: {reason}"),
            (Self::Seek, _) => format!(
                "rsync: [receiver] lseek of {name} returned -1, not {}: {reason}",
                offset.unwrap_or_default()
            ),
            (Self::Rename | Self::Copy, target) => format!(
                "rsync: [receiver] {} {name} -> \"{}\": {reason}",
                if self == Self::Copy { "copy" } else { "rename" },
                target.unwrap_or_default()
            ),
            (Self::Backup | Self::BackupCopy, backup) => {
                let role = if self == Self::BackupCopy {
                    "generator"
                } else {
                    "receiver"
                };
                let arrow = backup.map_or_else(String::new, |path| format!(" -> \"{path}\""));
                format!("rsync: [{role}] keep_backup failed: {name}{arrow}: {reason}")
            }
            (Self::BackupMkdir, dir) => format!(
                "rsync: [receiver] backup mkdir {} failed: {reason}",
                dir.unwrap_or_default()
            ),
            (Self::PartialDir, target) => format!(
                "Unable to create partial-dir for {} -- discarding completed file.",
                target.unwrap_or_default()
            ),
            (Self::BackupCollision, _) => {
                format!("backup path {name} is both a directory and a suffixed backup name")
            }
            (Self::BackupDir, _) => return None,
        };
        Some(line)
    }

    /// The line for a failed backup when the file is left alone and the run
    /// goes on, as with `--delay-updates`.
    ///
    /// It is [`Self::failure_line`], except that a `--backup-dir` that cannot be
    /// made is named too: no exit line follows that would tell the user why the
    /// file was not updated. rsync 3.5.3 prints nothing there and exits 0.
    #[must_use]
    pub fn skipped_backup_line(self, name: &str, target: Option<&Path>, reason: &str) -> String {
        self.failure_line(name, target, reason, None)
            .unwrap_or_else(|| format!("rsync: [receiver] backup mkdir {name} failed: {reason}"))
    }
}

/// Payload attached to a failed commit-path operation so the caller can name
/// both the operation and the path it acted on.
///
/// Upstream reports the operand of the failing call, not the final
/// destination: `rsyserr(FERROR_XFER, errno, "mkstemp %s failed",
/// full_fname(fnametmp))` (`receiver.c:486-487`). Both receivers
/// hand failures back as a plain [`io::Error`], so the operation and its
/// operand ride along inside it and are recovered with [`commit_op_failure`].
///
/// [`fmt::Display`] forwards to the underlying error verbatim, so a wrapped
/// error still renders exactly like the unwrapped one.
#[derive(Debug)]
struct CommitOpError {
    op: CommitOp,
    operand: PathBuf,
    destination: Option<PathBuf>,
    offset: Option<u64>,
    source: io::Error,
}

impl fmt::Display for CommitOpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.source, f)
    }
}

impl std::error::Error for CommitOpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Returns the commit-path operation an error came from, with the path that
/// operation acted on.
///
/// `None` for an error raised outside the annotated stages, so callers fall
/// back to whatever name they already have.
pub fn commit_op_failure(error: &io::Error) -> Option<(CommitOp, &Path)> {
    error
        .get_ref()?
        .downcast_ref::<CommitOpError>()
        .map(|e| (e.op, e.operand.as_path()))
}

/// Returns the second path the failing operation named, for the operations
/// whose upstream diagnostic prints two operands.
///
/// upstream `backup.c:945-946` reports `keep_backup failed: %s -> "%s"` -
/// `full_fname(fname)` and the backup destination `buf`. Only the code that
/// chose that destination knows it, so it is attached at the raising site
/// rather than reconstructed by the reporter. `None` whenever the operation
/// has a single operand, so callers render the one-operand form.
pub fn commit_op_destination(error: &io::Error) -> Option<&Path> {
    error
        .get_ref()?
        .downcast_ref::<CommitOpError>()?
        .destination
        .as_deref()
}

/// Returns the file offset a failed seek was made from or to, for the
/// operations whose upstream diagnostic prints it: [`CommitOp::Seek`] and an
/// in-place [`CommitOp::Write`] whose skip failed.
pub fn commit_op_offset(error: &io::Error) -> Option<u64> {
    error.get_ref()?.downcast_ref::<CommitOpError>()?.offset
}

/// Tags `source` with the operation that raised it, preserving its
/// [`io::ErrorKind`] so existing predicates keep classifying it unchanged.
///
/// An error an inner stage already tagged keeps that tag: the innermost stage
/// is the one upstream names, so a failed copy fallback stays a `copy` failure
/// when the rename that chose it wraps the error on the way out.
pub fn attach_commit_op(op: CommitOp, operand: &Path, source: io::Error) -> io::Error {
    attach_commit_op_between(op, operand, None, source)
}

/// [`attach_commit_op`] for a failed seek, recording the `offset` the
/// reporter prints after `not`.
pub fn attach_commit_op_at(
    op: CommitOp,
    operand: &Path,
    offset: u64,
    source: io::Error,
) -> io::Error {
    tag(op, operand, None, Some(offset), source)
}

/// [`attach_commit_op`] for an operation that moved `operand` to
/// `destination`, so the reporter can print both halves the way upstream does.
pub fn attach_commit_op_between(
    op: CommitOp,
    operand: &Path,
    destination: Option<&Path>,
    source: io::Error,
) -> io::Error {
    tag(op, operand, destination, None, source)
}

/// Tags a failure to make `dir`, a directory of a `--backup-dir` chain that
/// starts at `backup_root`.
///
/// Upstream makes the root itself elsewhere and answers its failure without a
/// message, so it is told apart from a directory below it.
///
/// upstream: rsync 3.5.3 backup.c `backup_name()` and `copy_valid_path()`.
pub fn attach_backup_mkdir(backup_root: &Path, dir: &Path, source: io::Error) -> io::Error {
    let op = if dir == backup_root {
        CommitOp::BackupDir
    } else {
        CommitOp::BackupMkdir
    };
    attach_commit_op_between(op, dir, Some(dir), source)
}

fn tag(
    op: CommitOp,
    operand: &Path,
    destination: Option<&Path>,
    offset: Option<u64>,
    source: io::Error,
) -> io::Error {
    if commit_op_failure(&source).is_some() {
        return source;
    }
    io::Error::new(
        source.kind(),
        CommitOpError {
            op,
            operand: operand.to_path_buf(),
            destination: destination.map(Path::to_path_buf),
            offset,
            source,
        },
    )
}

/// How a receiver answers a failed commit, decided by the operation that
/// failed - never by the errno. The one place the split is made, shared by the
/// network receiver and the local-copy executor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitDisposition {
    /// Report an `FERROR_XFER` line, skip the file and keep going (exit 23).
    SkipFile,
    /// Report the line with this code, then stop with `RERR_FILEIO` (11).
    Abort(MessageCode),
    /// Not a commit-path operation: hand the error back untouched.
    Propagate,
}

impl CommitDisposition {
    /// Classifies `error` by the [`CommitOp`] its
    /// raising site attached.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:486-489` - `mkstemp %s failed`, `return -1`: per-file.
    /// - `receiver.c:1386-1407` - `open %s failed`, then
    ///   `discard_receive_data()` and `continue`: per-file.
    /// - `rsync.c:999-1008` - `rename %s -> "%s"`, `finish_transfer()` returns
    ///   0 and `recv_files()` moves on: per-file.
    /// - `rsync.c:956-959` - a failed backup is `exit_cleanup(RERR_FILEIO)`,
    ///   also when the backup directory could not be made (`backup.c:498-500`).
    /// - `receiver.c:1454-1458` - a failed `close()` is
    ///   `rsyserr(FERROR, ...)` then `exit_cleanup(RERR_FILEIO)`, and so is a
    ///   failed `--fsync` (`receiver.c:714-716`).
    /// - `receiver.c:572-575` (append seek) and `receiver.c:690-692` (write)
    ///   are `rsyserr(FERROR_XFER, ...)` then `exit_cleanup(RERR_FILEIO)`.
    /// - rsync 3.5.3 receiver.c `recv_files()` - a failed staging-dir create is
    ///   `rprintf(FERROR_XFER, ...)`, `do_unlink_at(fnametmp)` and
    ///   `recv_ok = -1`: per-file. rsync 3.5.2 printed it at `FERROR` and
    ///   exited 0.
    #[must_use]
    pub fn of(error: &io::Error) -> Self {
        match commit_op_failure(error) {
            Some((
                CommitOp::Mkstemp
                | CommitOp::Open
                | CommitOp::Rename
                | CommitOp::Copy
                | CommitOp::PartialDir,
                _,
            )) => Self::SkipFile,
            Some((
                CommitOp::Backup
                | CommitOp::BackupCopy
                | CommitOp::BackupDir
                | CommitOp::BackupMkdir
                | CommitOp::BackupCollision
                | CommitOp::Write
                | CommitOp::Seek,
                _,
            )) => Self::Abort(MessageCode::ErrorXfer),
            Some((CommitOp::Close | CommitOp::Fsync, _)) => Self::Abort(MessageCode::Error),
            None => Self::Propagate,
        }
    }

    /// Whether the receiver ends the whole run on this disposition rather than
    /// moving on to the next file.
    ///
    /// upstream: `cleanup.c:119` - `_exit_cleanup()` is `NORETURN`, so no file
    /// after the failing one is touched.
    #[must_use]
    pub const fn stops_run(self) -> bool {
        matches!(self, Self::Abort(_) | Self::Propagate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each operation renders upstream's own wording; a copy fallback says
    /// `copy`, not `rename` (rsync.c:1000-1002, `ret == -2`).
    #[test]
    fn failure_line_mirrors_each_upstream_rsyserr() {
        let name = "\"/d/.a.XXXXXX\"";
        let target = Some(Path::new("a"));
        let reason = "Permission denied (13)";
        let cases = [
            (CommitOp::Mkstemp, None, "mkstemp \"/d/.a.XXXXXX\" failed"),
            (CommitOp::Open, None, "open \"/d/.a.XXXXXX\" failed"),
            (CommitOp::Close, None, "close failed on \"/d/.a.XXXXXX\""),
            (CommitOp::Write, None, "write failed on \"/d/.a.XXXXXX\""),
            (CommitOp::Fsync, None, "fsync failed on \"/d/.a.XXXXXX\""),
            (CommitOp::Rename, target, "rename \"/d/.a.XXXXXX\" -> \"a\""),
            (CommitOp::Copy, target, "copy \"/d/.a.XXXXXX\" -> \"a\""),
            (
                CommitOp::Backup,
                target,
                "keep_backup failed: \"/d/.a.XXXXXX\" -> \"a\"",
            ),
            (
                CommitOp::Backup,
                None,
                "keep_backup failed: \"/d/.a.XXXXXX\"",
            ),
        ];
        for (op, target, body) in cases {
            assert_eq!(
                op.failure_line(name, target, reason, None),
                Some(format!("rsync: [receiver] {body}: {reason}"))
            );
        }
        assert_eq!(
            CommitOp::BackupCopy.failure_line(name, target, reason, None),
            Some(format!(
                "rsync: [generator] keep_backup failed: {name} -> \"a\": {reason}"
            ))
        );
        assert_eq!(
            CommitOp::Seek.failure_line(name, None, reason, Some(4096)),
            Some(format!(
                "rsync: [receiver] lseek of {name} returned -1, not 4096: {reason}"
            ))
        );
        assert_eq!(
            CommitOp::PartialDir.failure_line(name, Some(Path::new("sub/a")), reason, None),
            Some("Unable to create partial-dir for sub/a -- discarding completed file.".into())
        );
        // upstream: rsync 3.5.3 backup.c backup_suffix_collision()
        assert_eq!(
            CommitOp::BackupCollision.failure_line("\"/d/bak/a.d\"", None, reason, None),
            Some(
                "backup path \"/d/bak/a.d\" is both a directory and a suffixed backup name".into()
            )
        );
        // upstream: backup.c:498-500 - a backup dir that cannot be made ends
        // the run with no line of its own.
        assert_eq!(
            CommitOp::BackupDir.failure_line(name, target, reason, None),
            None
        );
    }

    /// Without an exit line behind it, a silent failure would leave the user
    /// with an old file and no reason, so every backup failure gets a line.
    #[test]
    fn a_skipped_backup_always_has_a_line() {
        let (root, sub) = (Path::new("/w/bak"), Path::new("/w/bak/sub"));
        for (dir, printed) in [(root, "\"/w/bak\""), (sub, "/w/bak/sub")] {
            let denied = io::Error::from(io::ErrorKind::PermissionDenied);
            let error = attach_backup_mkdir(root, dir, denied);
            let (op, operand) = commit_op_failure(&error).expect("tagged");
            assert_eq!(
                op.skipped_backup_line(
                    &format!("\"{}\"", operand.display()),
                    commit_op_destination(&error),
                    "Permission denied (13)",
                ),
                format!("rsync: [receiver] backup mkdir {printed} failed: Permission denied (13)")
            );
            assert_eq!(
                CommitDisposition::of(&error),
                CommitDisposition::Abort(MessageCode::ErrorXfer),
                "without --delay-updates the run still ends here"
            );
        }
    }

    /// A completed file whose staging directory cannot be made is not
    /// delivered, so it must count as a transfer error like a failed rename.
    ///
    /// upstream: rsync 3.5.3 receiver.c `recv_files()` - `FERROR_XFER`.
    #[test]
    fn a_partial_dir_failure_skips_the_file_as_a_transfer_error() {
        let error = attach_commit_op(
            CommitOp::PartialDir,
            Path::new("/d/.~tmp~"),
            io::Error::from(io::ErrorKind::PermissionDenied),
        );
        assert_eq!(CommitDisposition::of(&error), CommitDisposition::SkipFile);
    }

    /// Only a skipped file lets the run go on; an abort, and any error that is
    /// not a commit-path failure, ends it at that file.
    ///
    /// upstream: rsync.c:956-959 and receiver.c:690-692 `exit_cleanup()`,
    /// against rsync.c:999-1008, which continues.
    #[test]
    fn only_a_skip_lets_the_run_continue() {
        assert!(!CommitDisposition::SkipFile.stops_run());
        assert!(CommitDisposition::Abort(MessageCode::ErrorXfer).stops_run());
        assert!(CommitDisposition::Abort(MessageCode::Error).stops_run());
        assert!(CommitDisposition::Propagate.stops_run());
    }

    /// The innermost stage names the failure: a copy fallback wrapped by the
    /// rename that chose it is still a copy.
    #[test]
    fn an_inner_tag_survives_an_outer_one() {
        let inner = attach_commit_op(
            CommitOp::Copy,
            Path::new("/t/.a"),
            io::Error::from(io::ErrorKind::StorageFull),
        );
        let outer = attach_commit_op(CommitOp::Rename, Path::new("/elsewhere"), inner);
        assert_eq!(
            commit_op_failure(&outer),
            Some((CommitOp::Copy, Path::new("/t/.a")))
        );
        assert_eq!(outer.kind(), io::ErrorKind::StorageFull);
    }
}
