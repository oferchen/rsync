//! Operator-supplied alternate-basis directory validation.
//!
//! upstream: `main.c:880` `check_alt_basis_dirs()`, called from both receiver
//! entry points - `main.c:1259` (server receiver) and `main.c:1446` (client
//! receiver) - right after `get_local_name()` has created and entered the
//! destination directory.
//!
//! The check is advisory: upstream warns and continues, leaving the exit code
//! untouched. Every `basis_link_stat()` caller in `generator.c` already treats
//! any stat failure as "no candidate in this basis dir", so a bad basis costs
//! the hard-link optimisation and nothing else. The warning exists so the
//! operator learns their `--link-dest` is stale instead of silently getting a
//! full copy.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use logging::warn_log;

use super::{ReferenceDirectory, ReferenceDirectoryKind};

/// Names the alt-dest option a basis directory came from.
///
/// upstream: `options.c:1468` `alt_dest_opt()`. Upstream reads the single
/// `alt_dest_type` in effect rather than a per-entry kind, which it can do
/// because combining two alt-dest options is rejected outright
/// (`options.c:1854-1858`, exit 1) - so at most one kind is ever present and the
/// per-entry kind carries exactly the same information.
fn alt_dest_opt(kind: ReferenceDirectoryKind) -> &'static str {
    match kind {
        ReferenceDirectoryKind::Compare => "--compare-dest",
        ReferenceDirectoryKind::Copy => "--copy-dest",
        ReferenceDirectoryKind::Link => "--link-dest",
    }
}

/// Returns an anchored basis as upstream prints it, below its absolute
/// `curr_dir`.
///
/// upstream: `main.c:898-911` joins a relative basis onto `curr_dir`, which is
/// the *destination* directory - upstream has already chdir'd there by the
/// time `check_alt_basis_dirs()` runs, so `--link-dest=../prev` means
/// "`../prev` relative to the destination", not to the invocation directory.
///
/// `curr_dir` is absolute for upstream because it is a real working directory,
/// so a basis anchored on a relative destination is absolutised against the
/// process cwd to print the same text. Deliberately not canonicalised: upstream
/// string-joins and does not resolve symlinks or `..` for this message.
fn absolute_basis(anchored: &Path) -> PathBuf {
    if anchored.is_absolute() {
        anchored.to_path_buf()
    } else {
        match env::current_dir() {
            Ok(cwd) => cwd.join(anchored),
            // Without a readable cwd there is no absolute form to report, so
            // fall back to the operator's own spelling rather than dropping
            // the warning entirely.
            Err(_) => anchored.to_path_buf(),
        }
    }
}

/// Warns about each `--compare-dest` / `--copy-dest` / `--link-dest` argument
/// that is missing or is not a directory, seen from `curr_dir`.
///
/// `curr_dir` is the directory `get_local_name()` left the receiver in and
/// `dest_dir_pending` is upstream's `dry_run > 1`, a dry run that did not
/// create it. The caller runs this only after it has created the destination,
/// as upstream does (`main.c:1259`, `main.c:1446`).
pub(crate) fn check_alt_basis_dirs(
    references: &[ReferenceDirectory],
    curr_dir: &Path,
    dest_dir_pending: bool,
) {
    for reference in references {
        let anchored = reference.anchored_at(curr_dir, dest_dir_pending);
        if let Some(warning) = anchored_basis_dir_warning(&anchored) {
            warn_log!("{warning}");
        }
    }
}

/// Returns the warning for a basis directory already anchored on the
/// receiver's `curr_dir` by [`ReferenceDirectory::anchored_at`], or `None`
/// when it is a directory.
///
/// upstream: `main.c:913-916` stats and prints the rewritten `basis_dir[j]`.
/// The stat only means something once `get_local_name()` has created the
/// destination: `dst/../basis` does not resolve while `dst` is missing, which
/// is why upstream runs the check after it and why the caller must too.
#[must_use]
pub fn anchored_basis_dir_warning(reference: &ReferenceDirectory) -> Option<String> {
    alt_basis_dir_warning(reference.kind, &reference.path, &absolute_basis(&reference.path))
}

/// Warns about ONE basis directory, given the path to stat and the spelling to
/// print.
///
/// Split out because the two are not always the same string. A daemon receiver
/// has `sanitize_paths` set (`clientserver.c:1068`), so `main.c:898`'s
/// `if (*bdir != '/' && (dry_run > 1 || !sanitize_paths))` skips the join onto
/// `curr_dir` and upstream stats and prints the *sanitized* value: relative for
/// a relative arg (`--link-dest arg does not exist: sibling`), absolute for an
/// absolute one, because `util1.c:1242-1249` re-roots an absolute arg at
/// `module_dir` inside the sanitize itself. Upstream can stat that relative
/// name because it chdir'd into the destination; oc does not, so the caller
/// supplies the absolute equivalent to stat and keeps upstream's spelling to
/// print.
///
/// Path resolution therefore belongs to the caller, which knows its own
/// anchoring rules; what is shared - and what must not be duplicated - is the
/// choice between the two diagnostics and their exact wording.
pub fn check_alt_basis_dir_at(kind: ReferenceDirectoryKind, stat_path: &Path, reported: &Path) {
    if let Some(warning) = alt_basis_dir_warning(kind, stat_path, reported) {
        warn_log!("{warning}");
    }
}

/// Returns the warning for ONE basis directory that is missing or is not a
/// directory.
///
/// upstream: `main.c:913-916` - `%s arg does not exist: %s` when the stat
/// fails, `%s arg is not a dir: %s` when it succeeds on a non-directory. Both
/// go to `FWARNING` and neither changes the exit code.
///
/// The stat follows symlinks (upstream uses `do_stat`, not `do_lstat`), so a
/// basis directory reached through a symlink is accepted silently.
fn alt_basis_dir_warning(
    kind: ReferenceDirectoryKind,
    stat_path: &Path,
    reported: &Path,
) -> Option<String> {
    let option = alt_dest_opt(kind);
    match fs::metadata(stat_path) {
        Ok(metadata) if metadata.is_dir() => None,
        Ok(_) => Some(format!("{option} arg is not a dir: {}", reported.display())),
        Err(_) => Some(format!("{option} arg does not exist: {}", reported.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use logging::{DiagnosticEvent, VerbosityConfig, drain_events, init};

    /// Collects the warning texts `check_alt_basis_dirs` emitted for a
    /// destination that exists, or would in a live run.
    fn warnings_for(references: &[ReferenceDirectory], destination: &Path) -> Vec<String> {
        warnings_at(references, destination, false)
    }

    /// Collects the warning texts `check_alt_basis_dirs` emitted.
    fn warnings_at(
        references: &[ReferenceDirectory],
        destination: &Path,
        dest_dir_pending: bool,
    ) -> Vec<String> {
        init(VerbosityConfig::default());
        drain_events();
        check_alt_basis_dirs(references, destination, dest_dir_pending);
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Info { message, .. } => Some(message),
                _ => None,
            })
            .collect()
    }

    fn link(path: impl Into<PathBuf>) -> ReferenceDirectory {
        ReferenceDirectory::new(ReferenceDirectoryKind::Link, path.into())
    }

    /// A real basis directory is accepted in silence - the non-vacuity
    /// companion for every warning row below. Without it, a helper that never
    /// warns at all would satisfy none of them and still look correct.
    #[test]
    fn an_existing_basis_directory_is_silent() {
        let temp = test_support::create_tempdir();
        let basis = temp.path().join("prev");
        fs::create_dir(&basis).expect("create basis");

        assert!(warnings_for(&[link(basis)], temp.path()).is_empty());
    }

    /// upstream: `main.c:914` - a missing arg reports `does not exist`.
    #[test]
    fn a_missing_basis_reports_does_not_exist() {
        let temp = test_support::create_tempdir();
        let basis = temp.path().join("absent");

        assert_eq!(
            warnings_for(&[link(&basis)], temp.path()),
            vec![format!(
                "--link-dest arg does not exist: {}",
                basis.display()
            )]
        );
    }

    /// upstream: `main.c:916` - an arg that exists but is not a directory
    /// reports `is not a dir`.
    #[test]
    fn a_plain_file_basis_reports_is_not_a_dir() {
        let temp = test_support::create_tempdir();
        let basis = temp.path().join("file");
        fs::write(&basis, b"not a directory").expect("write basis");

        assert_eq!(
            warnings_for(&[link(&basis)], temp.path()),
            vec![format!("--link-dest arg is not a dir: {}", basis.display())]
        );
    }

    /// ONE trailing separator is stripped, so the stat lands on the file and
    /// the message is `is not a dir` - not `does not exist`.
    ///
    /// upstream: `main.c:889-891`; measured against real 3.5.0.
    #[test]
    fn one_trailing_separator_is_stripped_before_the_stat() {
        let temp = test_support::create_tempdir();
        let basis = temp.path().join("file");
        fs::write(&basis, b"not a directory").expect("write basis");

        let mut with_slash = basis.clone().into_os_string();
        with_slash.push(std::path::MAIN_SEPARATOR_STR);

        assert_eq!(
            warnings_for(&[link(PathBuf::from(with_slash))], temp.path()),
            vec![format!("--link-dest arg is not a dir: {}", basis.display())],
            "a single trailing separator must be removed, exactly as upstream does"
        );
    }

    /// Only ONE separator is stripped: the second survives, `stat` fails with
    /// ENOTDIR, and the message flips to `does not exist` with the surviving
    /// separator still in the reported path.
    ///
    /// This is the row that a general path normalisation would get wrong.
    #[test]
    fn only_one_trailing_separator_is_stripped() {
        let temp = test_support::create_tempdir();
        let basis = temp.path().join("file");
        fs::write(&basis, b"not a directory").expect("write basis");

        let mut doubled = basis.clone().into_os_string();
        doubled.push(std::path::MAIN_SEPARATOR_STR);
        doubled.push(std::path::MAIN_SEPARATOR_STR);

        let mut reported = basis.into_os_string();
        reported.push(std::path::MAIN_SEPARATOR_STR);

        assert_eq!(
            warnings_for(&[link(PathBuf::from(doubled))], temp.path()),
            vec![format!(
                "--link-dest arg does not exist: {}",
                Path::new(&reported).display()
            )],
            "the surviving separator makes the stat fail, which selects the \
             other message - collapsing both would report `is not a dir`"
        );
    }

    /// A relative basis resolves against the DESTINATION, not the invocation
    /// directory. upstream: `main.c:898-911` joins onto `curr_dir`.
    #[test]
    fn a_relative_basis_resolves_against_the_destination() {
        let temp = test_support::create_tempdir();
        let destination = temp.path().join("dest");
        fs::create_dir(&destination).expect("create dest");

        assert_eq!(
            warnings_for(&[link("absent")], &destination),
            vec![format!(
                "--link-dest arg does not exist: {}",
                destination.join("absent").display()
            )],
            "the reported path must be anchored at the destination"
        );
    }

    /// The stat goes THROUGH the destination, so a sibling basis is only
    /// reachable once the destination exists. This is why the check has to run
    /// after `get_local_name()` created it: the same arguments warn before the
    /// mkdir and are silent after it.
    ///
    /// upstream: `main.c:1259`, `main.c:1446` - called after `get_local_name()`.
    #[cfg(unix)]
    #[test]
    fn a_sibling_basis_resolves_only_once_the_destination_exists() {
        let temp = test_support::create_tempdir();
        fs::create_dir(temp.path().join("basis")).expect("create basis");
        let destination = temp.path().join("dest");
        let references = [link("../basis")];

        assert_eq!(
            warnings_for(&references, &destination),
            vec![format!(
                "--link-dest arg does not exist: {}",
                destination.join("../basis").display()
            )],
            "before the mkdir the path through the destination cannot resolve"
        );

        fs::create_dir(&destination).expect("create dest");
        assert!(
            warnings_for(&references, &destination).is_empty(),
            "after the mkdir the sibling basis is found, as upstream finds it"
        );
    }

    /// A dry run never creates the destination, so upstream drops ONE leading
    /// `../` and stats the sibling directly instead of through the missing
    /// directory. upstream: `main.c:900-908` (`dry_run > 1`).
    #[test]
    fn a_pending_destination_reaches_a_sibling_basis_without_it() {
        let temp = test_support::create_tempdir();
        fs::create_dir(temp.path().join("basis")).expect("create basis");
        let destination = temp.path().join("dest");

        assert_eq!(
            warnings_at(&[link("../basis"), link("../absent")], &destination, true),
            vec![format!(
                "--link-dest arg does not exist: {}",
                temp.path().join("absent").display()
            )],
            "the existing sibling is silent and the missing one is named \
             without the destination component"
        );
    }

    /// A basis anchored on a relative destination is reported below the
    /// working directory, because upstream's `curr_dir` is always absolute.
    #[test]
    fn a_relatively_anchored_basis_is_reported_as_absolute() {
        let anchored = link("no-such-dest/../no-such-basis");
        let cwd = env::current_dir().expect("cwd");

        assert_eq!(
            anchored_basis_dir_warning(&anchored),
            Some(format!(
                "--link-dest arg does not exist: {}",
                cwd.join("no-such-dest/../no-such-basis").display()
            ))
        );
    }

    /// Each alt-dest option names itself. upstream: `options.c:1468`.
    #[test]
    fn each_alt_dest_kind_names_its_own_option() {
        let temp = test_support::create_tempdir();
        let basis = temp.path().join("absent");

        for (kind, expected) in [
            (ReferenceDirectoryKind::Compare, "--compare-dest"),
            (ReferenceDirectoryKind::Copy, "--copy-dest"),
            (ReferenceDirectoryKind::Link, "--link-dest"),
        ] {
            let reference = ReferenceDirectory::new(kind, basis.clone());
            assert_eq!(
                warnings_for(&[reference], temp.path()),
                vec![format!(
                    "{expected} arg does not exist: {}",
                    basis.display()
                )]
            );
        }
    }
}
