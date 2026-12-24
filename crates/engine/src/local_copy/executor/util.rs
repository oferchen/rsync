//! Shared filesystem helpers for local copy execution.

use std::fs;
use std::io;
use std::path::Path;

use crate::local_copy::LocalCopyError;

/// Returns `Some(path)` when `path` is non-empty, or `None` for empty paths.
pub(crate) fn non_empty_path(path: &Path) -> Option<&Path> {
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}

/// Follows a symlink and returns the metadata of its target.
pub(crate) fn follow_symlink_metadata(path: &Path) -> Result<fs::Metadata, LocalCopyError> {
    fs::metadata(path).map_err(|error| LocalCopyError::io("inspect symlink target", path, error))
}

/// `lstat` of a destination directory, with the entered transfer root followed.
///
/// The parent is resolved through the confined walk, so a directory behind a
/// symlink that leaves the destination is an error, not a directory whose
/// attributes could be set. See also [`follow_transfer_root`].
pub(crate) fn destination_directory_metadata(
    entered_root: Option<&Path>,
    path: &Path,
) -> io::Result<fast_io::EntryMetadata> {
    let existing = fast_io::destination_at::entry_metadata(path)?;
    Ok(follow_transfer_root(entered_root, path, existing))
}

/// Replaces the `lstat` of the entered transfer root by the stat of the
/// directory it leads to; every other entry keeps its `lstat`.
///
/// upstream: main.c:753 stats the destination with `do_stat()`, which follows a
/// symlink, and main.c:775-781 enters it with `change_dir()`. The root is `.`
/// from then on: the directory itself, with or without `--keep-dirlinks`. A
/// pinned root already names that directory. Without a pin (`--insecure-links`,
/// and always on Windows) its path still names the symlink.
///
/// `entered_root` is `None` when the destination was not entered: a lone entry
/// takes the destination's own name, and a dry run only pretends to create the
/// root. A symlink found there appeared during the run and stays an obstacle, as
/// in generator.c:1782 `gen_entry_stat()`.
pub(crate) fn follow_transfer_root(
    entered_root: Option<&Path>,
    path: &Path,
    existing: fast_io::EntryMetadata,
) -> fast_io::EntryMetadata {
    if entered_root != Some(path) || !existing.file_type().is_symlink() {
        return existing;
    }
    match fast_io::destination_at::metadata(path) {
        Ok(entered) if entered.is_dir() => entered,
        _ => existing,
    }
}

/// `unlink(2)` of an entry that makes room in the destination. On Windows it
/// goes through the open parent directory, and a path elsewhere is refused.
pub(crate) fn remove_destination_file(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use fast_io::destination_at::{Removal, remove_entry};
        remove_entry(path, Removal::File)
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(path)
    }
}

/// `rmdir(2)`, as [`remove_destination_file`].
pub(crate) fn remove_destination_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use fast_io::destination_at::{Removal, remove_entry};
        remove_entry(path, Removal::Directory)
    }
    #[cfg(not(windows))]
    {
        fs::remove_dir(path)
    }
}

/// Removes an empty directory that this run made or used up, such as a
/// relative `--partial-dir`, which may name a place outside the destination.
/// On Windows it goes through the open parent directory: the copy may hold the
/// directory itself.
pub(crate) fn remove_own_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use fast_io::destination_at::{Removal, remove_secure};
        remove_secure(path, Removal::Directory)
    }
    #[cfg(not(windows))]
    {
        fs::remove_dir(path)
    }
}

/// [`std::fs::remove_dir_all`], as [`remove_destination_file`].
pub(crate) fn remove_destination_tree(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use fast_io::destination_at::{Removal, remove_entry};
        remove_entry(path, Removal::Tree)
    }
    #[cfg(not(windows))]
    {
        fs::remove_dir_all(path)
    }
}

/// Removes what stands at the name of a backup: a directory with its contents
/// when `tree` is set, else a file. On Windows an entry below the destination
/// goes through its open parent directory; a `--backup-dir` elsewhere is used
/// by its path.
pub(crate) fn remove_stale_backup(path: &Path, tree: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        use fast_io::destination_at::{Removal, remove_secure};
        remove_secure(path, if tree { Removal::Tree } else { Removal::File })
    }
    #[cfg(not(windows))]
    {
        if tree {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Only the root that was entered is followed: neither another entry nor a
    /// root that was never entered may lead through a symlink.
    #[test]
    fn only_the_entered_root_is_followed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let link = temp.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(".", &link).expect("symlink");
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(".", &link).expect("symlink");
        for (entered_root, followed) in [
            (Some(link.as_path()), true),
            (Some(temp.path()), false),
            (None, false),
        ] {
            let found = destination_directory_metadata(entered_root, &link).expect("stat");
            assert_eq!(found.is_dir(), followed, "{entered_root:?}");
            assert_eq!(
                found.file_type().is_symlink(),
                !followed,
                "{entered_root:?}"
            );
        }
    }

    #[test]
    fn non_empty_path_returns_none_for_empty_path() {
        let empty = Path::new("");
        assert!(non_empty_path(empty).is_none());
    }

    #[test]
    fn non_empty_path_returns_some_for_regular_path() {
        let path = Path::new("/some/path");
        assert_eq!(non_empty_path(path), Some(path));
    }

    #[test]
    fn non_empty_path_returns_some_for_single_char_path() {
        let path = Path::new("a");
        assert_eq!(non_empty_path(path), Some(path));
    }

    #[test]
    fn non_empty_path_returns_some_for_dot() {
        let path = Path::new(".");
        assert_eq!(non_empty_path(path), Some(path));
    }

    #[test]
    fn non_empty_path_returns_some_for_root() {
        let path = Path::new("/");
        assert_eq!(non_empty_path(path), Some(path));
    }

    #[test]
    fn non_empty_path_returns_some_for_relative_path() {
        let path = Path::new("relative/path/to/file.txt");
        assert_eq!(non_empty_path(path), Some(path));
    }

    #[test]
    fn follow_symlink_metadata_returns_error_for_nonexistent_path() {
        let result = follow_symlink_metadata(Path::new("/nonexistent/path/12345"));
        assert!(result.is_err());
    }

    #[test]
    fn follow_symlink_metadata_returns_ok_for_existing_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("test.txt");
        std::fs::write(&path, b"content").expect("write");

        let result = follow_symlink_metadata(&path);
        assert!(result.is_ok());
        let metadata = result.unwrap();
        assert!(metadata.is_file());
    }

    #[test]
    fn follow_symlink_metadata_returns_ok_for_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let result = follow_symlink_metadata(temp.path());
        assert!(result.is_ok());
        let metadata = result.unwrap();
        assert!(metadata.is_dir());
    }
}
