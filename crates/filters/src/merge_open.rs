//! Reading a per-directory filter merge file without following a planted symlink.
//!
//! During a recursive scan the sender opens a merge file from *each* scanned
//! directory, composing the path as `<scanned dir>/<merge pattern>`. Every one
//! of those directories may be attacker-controlled, so an unprivileged user can
//! plant the merge name as a symlink to any file the privileged rsync can read.
//! Its bytes are then parsed as filter rules, which both shapes what transfers
//! and discloses the target verbatim under `--debug=FILTER`.
//!
//! Upstream opens these through the same component walk it uses for every other
//! operator-named auxiliary file: follow a symlink only when it is owned by
//! uid 0 or our effective uid, refuse any other-uid one. For a merge file it
//! additionally arms the confinement-root refusal, because the merge pattern is
//! peer-supplied and ownership cannot bound where it points.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/exclude.c:1683` - `parse_filter_file()` opens the merge file.
//! - `rsync-3.5.2/exclude.c:910-913` - `push_local_filters()` calls it per
//!   scanned directory.
//! - `rsync-3.5.2/exclude.c:1680-1684` - the `operator_path_resolve = 1` that
//!   wraps that open.
//! - `rsync-3.5.2/syscall.c:744` - `open_no_attacker_symlinks()`; the trust
//!   rule is at `syscall.c:499`.

use std::io;
use std::path::{Path, PathBuf};

/// A per-directory merge file whose rules cannot be known, which ends the run.
///
/// rsync 3.5.2 waits in open() for a writer (exclude.c:1683). Waiting would let
/// whoever can write to a scanned directory block every transfer of it, and
/// going on without the rules would let `--delete` remove what they protect.
#[derive(Debug)]
pub struct PerDirMergeStop {
    path: PathBuf,
    reason: String,
}

impl PerDirMergeStop {
    /// Returns the stop carried by `error`, if it is one.
    #[must_use]
    pub fn of(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }

    /// The same stop, naming its file relative to the first of `roots` that
    /// holds it, or by its last component when none does.
    ///
    /// A daemon passes the spellings of its module's root: the line goes to the
    /// client, which must not learn where the module is.
    #[must_use]
    pub fn relative_to(&self, roots: &[&Path]) -> io::Error {
        let name = roots
            .iter()
            .find_map(|root| self.path.strip_prefix(root).ok())
            .or_else(|| self.path.file_name().map(Path::new))
            .unwrap_or(Path::new("."));
        io::Error::other(Self {
            path: name.to_path_buf(),
            reason: self.reason.clone(),
        })
    }

    fn into_io(path: &Path, reason: String) -> io::Error {
        io::Error::other(Self {
            path: crate::per_dir_merge_report_name(path),
            reason,
        })
    }
}

/// upstream: exclude.c:1711-1716 parse_filter_file() - the line for a filter
/// file that cannot be opened, before `exit_cleanup(RERR_FILEIO)`.
impl std::fmt::Display for PerDirMergeStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to open exclude file {}: {}",
            self.path.display(),
            self.reason
        )
    }
}

impl std::error::Error for PerDirMergeStop {}

/// Reads the merge file a per-directory rule names in a scanned directory.
/// `None` adds no rules.
///
/// The file is opened as by the other merge files, but without waiting for the
/// other end of a FIFO.
///
/// upstream: exclude.c:1703-1722 parse_filter_file() - a file that cannot be
/// opened is skipped without `XFLG_FATAL_ERRORS`, which the per-directory calls
/// (exclude.c:827, :912) do not pass.
///
/// # Errors
///
/// An error carrying a [`PerDirMergeStop`] when the file is a FIFO, or when
/// another process holds a lease on it that cannot be waited for. Any other
/// read error as it is.
pub fn read_per_dir_merge_file(path: &Path) -> io::Result<Option<String>> {
    read_scanned(path, |_| false)
}

/// Reads a file as [`read_per_dir_merge_file`] does, for a caller that must
/// know when rules were lost.
///
/// # Errors
///
/// As there, and [`io::ErrorKind::PermissionDenied`] for a file that may not
/// be opened.
pub fn read_known_per_dir_merge_file(path: &Path) -> io::Result<Option<String>> {
    #[cfg(unix)]
    let read = fast_io::operator_read_scanned_file_confined(path);
    #[cfg(not(unix))]
    let read = std::fs::read_to_string(path).map(Some);
    match read {
        Ok(Some(contents)) => Ok(Some(contents)),
        Ok(None) => Err(PerDirMergeStop::into_io(path, "it is a FIFO".to_owned())),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(PerDirMergeStop::into_io(
            path,
            logging::upstream_errno_text(&error),
        )),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || is_refusal(&error) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Reads the merge file in a directory above the transfer as
/// [`read_per_dir_merge_file`] does.
///
/// # Errors
///
/// As there, and a [`PerDirMergeStop`] for a file that the user may read but
/// that this process's own sandbox denies: rsync 3.5.2 has no sandbox and
/// applies its rules, so going on without them would send or delete what they
/// protect.
pub(crate) fn read_parent_merge_file(path: &Path) -> io::Result<Option<String>> {
    #[cfg(unix)]
    let sandboxed = fast_io::may_read_by_mode;
    #[cfg(not(unix))]
    let sandboxed = |_: &Path| false;
    read_scanned(path, sandboxed)
}

/// Reads `path`; a refusal that `sandboxed` attributes to this process's own
/// sandbox stops the run.
fn read_scanned(path: &Path, sandboxed: impl Fn(&Path) -> bool) -> io::Result<Option<String>> {
    match read_known_per_dir_merge_file(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            if sandboxed(path) {
                let reason = logging::upstream_errno_text(&error);
                Err(PerDirMergeStop::into_io(path, reason))
            } else {
                Ok(None)
            }
        }
        read => read,
    }
}

/// Read a per-directory merge file, refusing an attacker-owned symlink and any
/// path that resolves outside the session's confinement root.
///
/// The platform seam lives here rather than at each call site. On non-Unix
/// targets the ownership walk has no meaning - there is no `st_uid` to trust -
/// and this degrades to a plain read, matching how the rest of the tree gates
/// `fast_io`'s operator-path helpers.
///
/// # Why the confinement and not the ownership walk alone
///
/// The merge PATTERN travels over the protocol as a filter rule, not in the
/// argv an `rrsync` wrapper validates, so the peer chooses it: `:-s
/// ../outside-secret` names a file beside the restricted directory. Ownership
/// cannot judge that - the escape needs no symlink at all, and where one is
/// used a non-chrooted daemon writes `--backup-dir` entries as root, so a raced
/// link is root-owned and the walk trusts it by design. An exclude-only merge
/// then turns every line of the file into a pattern, so nothing fails to parse
/// and the file's contents come back to the peer as absences from the file
/// list. Judging where the open LANDS is what closes that.
///
/// The daemon's own `filter` / `include from` / `exclude from` parameters are
/// deliberately not read through here: they are operator-configured and
/// legitimately live outside the module.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/exclude.c:1668-1684` - `parse_filter_file()` wraps its
///   `open_no_attacker_symlinks()` in `operator_path_resolve = 1`, scoped by
///   `if (!daemon_config_filter_file)`.
/// - `rsync-3.5.2/syscall.c:232-291` - `abspath_outside_confinement()`, the
///   refusal that flag arms.
pub(crate) fn read_to_string(path: &Path) -> io::Result<String> {
    #[cfg(unix)]
    {
        fast_io::operator_read_to_string_confined(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::read_to_string(path)
    }
}

/// Read a merge file as raw bytes through the same hardened open as
/// [`read_to_string`], for a source whose bytes need not be UTF-8.
///
/// upstream: exclude.c:1504 get_cvs_excludes() reads `$HOME/.cvsignore` with
/// parse_filter_file(), so it takes the open at exclude.c:1680-1684 like every
/// other merge file.
pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::io::Read as _;

        let mut contents = Vec::new();
        fast_io::operator_open_read_confined(path)?.read_to_end(&mut contents)?;
        Ok(contents)
    }
    #[cfg(not(unix))]
    {
        std::fs::read(path)
    }
}

/// Whether `error` is the ownership walk refusing an untrusted symlink.
///
/// Callers must treat this exactly as they treat a missing merge file. Upstream
/// invokes `parse_filter_file()` with `XFLG_ANCHORED2ABS` and *not*
/// `XFLG_FATAL_ERRORS`, so a merge file it cannot open is silently skipped: no
/// rule is added and the transfer proceeds. Surfacing the refusal as an error
/// would abort a transfer that upstream completes.
pub(crate) fn is_refusal(error: &io::Error) -> bool {
    fast_io::is_symlink_refusal(error)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A daemon's client must not learn where the module is, also when the
    /// file is spelled through another path than the module.
    #[test]
    fn a_stop_is_named_below_the_root_or_by_its_last_component() {
        let error = PerDirMergeStop::into_io(Path::new("/srv/real/m/.rules"), "why".to_owned());
        let stop = PerDirMergeStop::of(&error).expect("a stop");
        for (roots, name) in [
            (&["/srv/link", "/srv/real"][..], "m/.rules"),
            (&["/"], "srv/real/m/.rules"),
            (&["/srv/other"], ".rules"),
            (&[], ".rules"),
        ] {
            let roots: Vec<&Path> = roots.iter().map(Path::new).collect();
            let named = stop.relative_to(&roots);
            assert!(PerDirMergeStop::of(&named).is_some(), "{roots:?}");
            assert_eq!(
                named.to_string(),
                format!("failed to open exclude file {name}: why"),
                "{roots:?}"
            );
        }
    }

    /// The refusal predicate must recognise the walk's `ELOOP` and nothing else.
    ///
    /// If it widened to any error, a genuinely broken merge file would be
    /// silently ignored instead of reported; if it narrowed to nothing, a
    /// refused symlink would abort a transfer upstream completes.
    #[test]
    fn only_the_symlink_refusal_counts_as_a_refusal() {
        let refusal = io::Error::from_raw_os_error(fast_io::errno::ELOOP);
        assert!(is_refusal(&refusal), "ELOOP is the walk's security refusal");

        for other in [
            fast_io::errno::ENOENT,
            fast_io::errno::EACCES,
            fast_io::errno::ENOTDIR,
            fast_io::errno::EIO,
        ] {
            let error = io::Error::from_raw_os_error(other);
            assert!(
                !is_refusal(&error),
                "errno {other} must not be mistaken for the refusal"
            );
        }
    }

    /// A merge file reached through a symlink the caller owns must still be
    /// read. The walk follows uid-0 and own-euid links by design, so this is
    /// the direction a refuse-all resolver would break - and an operator who
    /// keeps `.rsync-filter` behind a symlinked directory would lose their
    /// rules silently.
    #[test]
    fn a_self_owned_symlink_is_still_followed() {
        use std::os::unix::fs::symlink;

        let dir = test_support::create_tempdir();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).expect("create real dir");
        std::fs::write(real.join("rules"), b"- *.tmp\n").expect("write merge file");
        symlink(&real, dir.path().join("link")).expect("plant self-owned symlink");

        let contents =
            read_to_string(&dir.path().join("link").join("rules")).expect("read through symlink");

        assert_eq!(contents, "- *.tmp\n");
    }
}
