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
//! - `exclude.c:1698` - `parse_filter_file()` opens the merge file.
//! - `exclude.c:910-913` - `push_local_filters()` calls it per
//!   scanned directory.
//! - `exclude.c:1695-1699` - the `operator_path_resolve = 1` that
//!   wraps that open.
//! - `syscall.c:861` - `open_no_attacker_symlinks()`; the trust
//!   rule is at `syscall.c:665`.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::rule_source::RuleSource;

/// A merge file whose rules cannot be known, which ends the run: going on
/// without the rules would let `--delete` remove what they protect.
///
/// Most are per-directory files. rsync 3.5.2 waits in open() for a FIFO's
/// writer (exclude.c:1698). Waiting would let whoever can write to a scanned
/// directory block every transfer of it.
#[derive(Clone, Debug)]
pub struct PerDirMergeStop {
    path: PathBuf,
    failure: Failure,
}

/// Why the rules of a merge file cannot be known.
#[derive(Clone, Debug)]
enum Failure {
    /// It could not be opened, for this reason.
    Open(String),
    /// It opened and could not be read, for this reason.
    Read(String),
    /// As `Read`, but the contents of a file named it. Its name and the reason
    /// may not be shown; this tells where it was named.
    ReadNamedByFile(String),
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
            failure: self.failure.clone(),
        })
    }

    /// The stop for a file that opened and could not be read.
    ///
    /// `contents` is the provenance of the file's own contents: anything but
    /// [`RuleSource::Argument`] means that a rule out of a file named it.
    #[must_use]
    pub fn unread(name: &Path, error: &io::Error, contents: RuleSource<'_>) -> Self {
        let failure = if contents.is_from_file() {
            Failure::ReadNamedByFile(contents.rule_text("").into_owned())
        } else {
            Failure::Read(logging::upstream_errno_text(error))
        };
        Self {
            path: name.to_path_buf(),
            failure,
        }
    }

    /// Whether the line is printed without the program and the process, as
    /// rprintf() does and rsyserr() does not.
    #[must_use]
    pub const fn is_bare(&self) -> bool {
        matches!(self.failure, Failure::ReadNamedByFile(_))
    }

    /// The line to print, for `program` and the process `role`.
    #[must_use]
    pub fn line(&self, program: &str, role: &str) -> String {
        if self.is_bare() {
            self.to_string()
        } else {
            format!("{program}: [{role}] {self}")
        }
    }

    fn into_io(path: &Path, reason: String) -> io::Error {
        io::Error::other(Self {
            path: crate::per_dir_merge_report_name(path),
            failure: Failure::Open(reason),
        })
    }
}

/// upstream: exclude.c parse_filter_file() - the line for a filter file that
/// cannot be opened (:1711-1716), and the one after `ferror()`, which consults
/// no `XFLG_FATAL_ERRORS`. `exit_cleanup(RERR_FILEIO)` follows each.
impl std::fmt::Display for PerDirMergeStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.path.display();
        match &self.failure {
            Failure::Open(reason) => write!(f, "failed to open exclude file {path}: {reason}"),
            Failure::Read(reason) => write!(f, "failed to read filter file {path}: {reason}"),
            Failure::ReadNamedByFile(rule) => write!(f, "failed to read filter file {rule}"),
        }
    }
}

impl std::error::Error for PerDirMergeStop {}

/// The error for a file that opened and then failed with `error`: a stop,
/// except for contents that were read and are not UTF-8.
fn read_error(path: &Path, error: io::Error, contents: RuleSource<'_>) -> io::Error {
    if error.kind() == io::ErrorKind::InvalidData {
        return error;
    }
    let name = crate::per_dir_merge_report_name(path);
    io::Error::other(PerDirMergeStop::unread(&name, &error, contents))
}

/// Reads the merge file a per-directory rule names in a scanned directory.
/// `None` adds no rules.
///
/// The file is opened as by the other merge files, but without waiting for the
/// other end of a FIFO. `contents` is as for [`PerDirMergeStop::unread`].
///
/// upstream: exclude.c:1721-1740 parse_filter_file() - a file that cannot be
/// opened is skipped without `XFLG_FATAL_ERRORS`, which the per-directory calls
/// (exclude.c:827, :912) do not pass.
///
/// # Errors
///
/// An error carrying a [`PerDirMergeStop`] when the file is a FIFO, when
/// another process holds a lease on it that cannot be waited for, or when it
/// opened and could not be read. Any other error as it is.
pub fn read_per_dir_merge_file(
    path: &Path,
    contents: RuleSource<'_>,
) -> io::Result<Option<String>> {
    read_scanned(path, contents, |_| false)
}

/// Reads a file as [`read_per_dir_merge_file`] does, for a caller that must
/// know when rules were lost.
///
/// # Errors
///
/// As there, and [`io::ErrorKind::PermissionDenied`] for a file that may not
/// be opened.
pub fn read_known_per_dir_merge_file(
    path: &Path,
    contents: RuleSource<'_>,
) -> io::Result<Option<String>> {
    #[cfg(unix)]
    let read = fast_io::operator_read_scanned_file_confined(path);
    #[cfg(not(unix))]
    let read = File::open(path).map(|file| Some(io::read_to_string(file)));
    match read {
        Ok(Some(Ok(text))) => Ok(Some(text)),
        Ok(Some(Err(error))) => Err(read_error(path, error, contents)),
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
pub(crate) fn read_parent_merge_file(
    path: &Path,
    contents: RuleSource<'_>,
) -> io::Result<Option<String>> {
    #[cfg(unix)]
    let sandboxed = fast_io::may_read_by_mode;
    #[cfg(not(unix))]
    let sandboxed = |_: &Path| false;
    read_scanned(path, contents, sandboxed)
}

/// Reads `path`; a refusal that `sandboxed` attributes to this process's own
/// sandbox stops the run.
fn read_scanned(
    path: &Path,
    contents: RuleSource<'_>,
    sandboxed: impl Fn(&Path) -> bool,
) -> io::Result<Option<String>> {
    match read_known_per_dir_merge_file(path, contents) {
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
/// - `exclude.c:1683-1699` - `parse_filter_file()` wraps its
///   `open_no_attacker_symlinks()` in `operator_path_resolve = 1`, scoped by
///   `if (!daemon_config_filter_file)`.
/// - `syscall.c:289-335` - `abspath_outside_confinement()`, the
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

/// Opens a merge file through the same hardened open as [`read_to_string`].
fn open(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        fast_io::operator_open_read_confined(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

/// Reads the file that a `. FILE` rule out of a merge file names. The rule
/// stands at `rule`.
///
/// # Errors
///
/// An error carrying a [`PerDirMergeStop`] when the file opened and could not
/// be read. Any other error as it is.
pub fn read_nested_merge_file(path: &Path, rule: RuleSource<'_>) -> io::Result<String> {
    io::read_to_string(open(path)?)
        .map_err(|error| read_error(path, error, rule.of_named_file().as_source()))
}

/// Reads `$HOME/.cvsignore`, whose bytes need not be UTF-8, for a `C` rule that
/// stands at `rule`. `None` means that the file cannot be opened.
///
/// upstream: exclude.c:1504 get_cvs_excludes() reads it with
/// parse_filter_file(), so it takes the open at exclude.c:1695-1699 like every
/// other merge file, and a read error ends the run.
pub(crate) fn read_home_cvsignore(
    path: &Path,
    rule: RuleSource<'_>,
) -> Result<Option<Vec<u8>>, PerDirMergeStop> {
    let Ok(mut file) = open(path) else {
        return Ok(None);
    };
    let mut contents = Vec::new();
    match file.read_to_end(&mut contents) {
        Ok(_) => Ok(Some(contents)),
        Err(error) => {
            let contents = rule.of_named_file();
            Err(PerDirMergeStop::unread(path, &error, contents.as_source()))
        }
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

    /// Whoever chose the name in a merge file may read the message. The name
    /// and the reason would tell them what exists where, and a program name in
    /// front of the line is not what rsync prints.
    ///
    /// upstream: exclude.c parse_filter_file() - `named_by_file` picks
    /// rprintf() with rule_text() over rsyserr().
    #[test]
    fn an_unread_file_that_a_file_named_is_not_shown() {
        let error = io::Error::from_raw_os_error(fast_io::errno::EISDIR);
        let line = |rule: RuleSource<'_>| {
            let contents = rule.of_named_file();
            PerDirMergeStop::unread(Path::new("/d/x"), &error, contents.as_source())
                .line("rsync", "sender")
        };
        assert_eq!(
            line(RuleSource::Argument),
            format!(
                "rsync: [sender] failed to read filter file /d/x: {}",
                logging::upstream_errno_text(&error)
            )
        );
        let in_a_file = RuleSource::File {
            name: "/d/.f",
            line: 3,
        };
        assert_eq!(
            line(in_a_file),
            "failed to read filter file <rule from a file named at /d/.f line 3>"
        );
        let deferred =
            PerDirMergeStop::unread(Path::new("/d/x"), &error, RuleSource::FileReadEarlier);
        assert_eq!(
            deferred.line("rsync", "sender"),
            "failed to read filter file <rule from a file read earlier>"
        );
    }

    /// A file that opens and cannot be read ends the run, whoever reads it: its
    /// rules may protect files. One that does not open, or whose bytes are not
    /// UTF-8, is another matter and must not become this stop.
    #[test]
    fn only_a_read_that_fails_is_a_stop() {
        let dir = test_support::create_tempdir();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir(at("dir")).expect("mkdir");
        std::fs::write(at("bytes"), b"- \xff\n").expect("write");

        let argument = RuleSource::Argument;
        let home = read_home_cvsignore(&at("dir"), argument).expect_err("home");
        for error in [
            read_per_dir_merge_file(&at("dir"), argument).expect_err("scanned"),
            read_parent_merge_file(&at("dir"), argument).expect_err("above"),
            read_nested_merge_file(&at("dir"), argument).expect_err("nested"),
            io::Error::other(home),
        ] {
            let stop = PerDirMergeStop::of(&error).expect("a stop").to_string();
            assert!(stop.starts_with("failed to read filter file "), "{stop}");
        }
        for error in [
            read_per_dir_merge_file(&at("bytes"), argument).expect_err("scanned"),
            read_nested_merge_file(&at("bytes"), argument).expect_err("nested"),
            read_nested_merge_file(&at("absent"), argument).expect_err("absent"),
        ] {
            assert!(PerDirMergeStop::of(&error).is_none(), "{error}");
        }
        let absent = read_per_dir_merge_file(&at("absent"), argument);
        assert_eq!(absent.expect("passed over"), None);
        let home = read_home_cvsignore(&at("absent"), argument);
        assert_eq!(home.expect("passed over"), None);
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
