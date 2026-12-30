//! The calls of [`std::fs`] that make, move and remove names, for entries of
//! the destination.
//!
//! On Windows an entry below the entered destination is reached through its
//! open parent directory, so a directory that is replaced by a link during the
//! run leads no call elsewhere. A path that lies elsewhere, such as an absolute
//! `--backup-dir`, is used as it is, and with `--insecure-links` every path that
//! is not directly in the destination. On
//! other systems these are the functions of `std` themselves: Unix has its own
//! confined calls, and what is left uses a path there.

#[cfg(not(windows))]
pub use std::fs::{
    create_dir, create_dir_all, hard_link, remove_dir, remove_dir_all, remove_file, rename,
};

#[cfg(windows)]
pub use held::{
    clone_new, clones_files_into, commit, commit_by_copy, create_dir, create_dir_all, create_new,
    create_new_like, hard_link, is_encrypted, move_by_copy, open_in_place, remove_dir,
    remove_dir_all, remove_file, rename, symlink,
};

/// Opens a file for writing where it is; with `create` it is made when it does
/// not exist. Its content is kept.
///
/// # Errors
///
/// The error of the open.
#[cfg(not(windows))]
pub fn open_in_place(path: &std::path::Path, create: bool) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(create)
        .write(true)
        .truncate(false)
        .open(path)
}

#[cfg(windows)]
mod held {
    use std::fs::{File, Metadata};
    use std::io;
    use std::os::windows::fs::MetadataExt;
    use std::path::Path;
    use std::sync::Arc;

    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD};
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_ENCRYPTED, FILE_GENERIC_READ,
        FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
    };

    use crate::destination_at::{Removal, remove_secure};
    use crate::platform_copy::refs_clone;
    use crate::same_fs::files_same_device;
    use crate::win_at::{self, Kind, Leaf, New};
    use crate::win_held_dir::{self, LastName, Outside, ParentLink, open_entry};
    use crate::win_symlink;

    /// [`std::fs::remove_file`].
    ///
    /// # Errors
    ///
    /// The refusal of a link in the path ([`crate::is_symlink_refusal`]) or the
    /// error of the call. So it is for every function here.
    pub fn remove_file(path: &Path) -> io::Result<()> {
        remove_secure(path, Removal::File)
    }

    /// [`std::fs::remove_dir`].
    ///
    /// # Errors
    ///
    /// As [`remove_file`].
    pub fn remove_dir(path: &Path) -> io::Result<()> {
        remove_secure(path, Removal::Directory)
    }

    /// [`std::fs::remove_dir_all`]; below the destination each entry is tried
    /// once.
    ///
    /// # Errors
    ///
    /// As [`remove_file`].
    pub fn remove_dir_all(path: &Path) -> io::Result<()> {
        remove_secure(path, Removal::Tree)
    }

    /// [`std::fs::create_dir`].
    ///
    /// # Errors
    ///
    /// As [`remove_file`].
    pub fn create_dir(path: &Path) -> io::Result<()> {
        match win_held_dir::entry(path, Outside::Allowed)? {
            Some((parent, name)) => win_at::create(&parent, &name, New::Directory).map(drop),
            None => std::fs::create_dir(path),
        }
    }

    /// [`std::fs::create_dir_all`]. A link to a directory at `path` counts as
    /// the directory only while it stays below the destination.
    ///
    /// # Errors
    ///
    /// As [`remove_file`].
    pub fn create_dir_all(path: &Path) -> io::Result<()> {
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        let made = match (create_dir(path), path.parent()) {
            (Err(error), Some(above)) if error.kind() == io::ErrorKind::NotFound => {
                create_dir_all(above)?;
                create_dir(path)
            }
            (made, _) => made,
        };
        match made {
            Err(error) => match open_entry(path, 0, LastName::Followed, Outside::Allowed)
                .and_then(|found| found.metadata())
            {
                Ok(found) if found.is_dir() => Ok(()),
                Err(refusal) if crate::is_symlink_refusal(&refusal) => Err(refusal),
                _ => Err(error),
            },
            Ok(()) => Ok(()),
        }
    }

    /// Creates a file that must not exist, for writing, renaming and removing.
    ///
    /// # Errors
    ///
    /// As [`remove_file`]; `AlreadyExists` when the name is taken, by a link
    /// too.
    pub fn create_new(path: &Path) -> io::Result<File> {
        match win_held_dir::entry(path, Outside::Allowed)? {
            Some((parent, name)) => win_at::create(&parent, &name, New::File),
            None => crate::create_new_no_follow(path),
        }
    }

    /// [`create_new`] of a file that is hidden, a system file or encrypted when
    /// `source` is. Whether the file system did encrypt it, [`is_encrypted`]
    /// tells.
    ///
    /// # Errors
    ///
    /// As [`create_new`].
    pub fn create_new_like(path: &Path, source: &Metadata) -> io::Result<File> {
        let (parent, name) = win_held_dir::place(path, ParentLink::Followed)?;
        win_at::create_like(&parent, &name, source)
    }

    /// Whether the content is stored encrypted (EFS).
    #[must_use]
    pub fn is_encrypted(found: &Metadata) -> bool {
        found.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0
    }

    /// Whether a new file at `path` can be a clone: its directory is on ReFS.
    #[must_use]
    pub fn clones_files_into(path: &Path) -> bool {
        win_held_dir::place(path, ParentLink::Followed)
            .is_ok_and(|(parent, _)| refs_clone::directory_cluster_size(&parent).is_some())
    }

    /// Creates a file that must not exist as a clone of the open `source`, whose
    /// blocks it shares until one of the two is written.
    ///
    /// `false` when that is not possible here, which takes one ReFS volume for
    /// both and a source that is not encrypted; no file is left then. The new
    /// file is hidden or a system file when the source is.
    ///
    /// # Errors
    ///
    /// As [`create_new`].
    pub fn clone_new(source: &File, path: &Path) -> io::Result<bool> {
        let (parent, name) = win_held_dir::place(path, ParentLink::Followed)?;
        let Some(cluster_size) = refs_clone::directory_cluster_size(&parent) else {
            return Ok(false);
        };
        if files_same_device(source, &parent) != Some(true) {
            return Ok(false);
        }
        let found = source.metadata()?;
        if is_encrypted(&found) {
            return Ok(false);
        }
        let file = win_at::create_like(&parent, &name, &found)?;
        let cloned = refs_clone::clone_whole(source, &file, cluster_size).is_ok();
        drop(file);
        if !cloned {
            win_at::remove(&parent, &name, Kind::NotDirectory)?;
        }
        Ok(cloned)
    }

    /// Opens a file for writing where it is; with `create` it is made when it
    /// does not exist. Its content is kept.
    ///
    /// # Errors
    ///
    /// As [`remove_file`]; below the destination also the refusal of a link in
    /// place of the file.
    pub fn open_in_place(path: &Path, create: bool) -> io::Result<File> {
        match win_held_dir::entry(path, Outside::Allowed)? {
            Some((parent, name)) => win_at::open_in_place(&parent, &name, create),
            None => std::fs::OpenOptions::new()
                .create(create)
                .write(true)
                .truncate(false)
                .open(path),
        }
    }

    /// [`std::fs::hard_link`]: `link` becomes a second name of `original`.
    ///
    /// # Errors
    ///
    /// As [`remove_file`].
    pub fn hard_link(original: &Path, link: &Path) -> io::Result<()> {
        let original = open_entry(
            original,
            FILE_WRITE_ATTRIBUTES,
            LastName::Itself,
            Outside::Allowed,
        )?;
        let (parent, name) = win_held_dir::place(link, ParentLink::Followed)?;
        win_at::hard_link(&original, &parent, &name)
    }

    /// Creates `link`, a symbolic link with the text `target`, to a directory
    /// when `directory` is set.
    ///
    /// Without the right to create symbolic links a directory gets a junction
    /// instead. An administrator has that right only while it is switched on in
    /// the thread, which is the caller's to do.
    ///
    /// # Errors
    ///
    /// As [`remove_file`]; `ERROR_PRIVILEGE_NOT_HELD` for a link to a file
    /// without that right. No entry is left then.
    pub fn symlink(target: &Path, link: &Path, directory: bool) -> io::Result<()> {
        let Some((parent, name)) = win_held_dir::entry(link, Outside::Allowed)? else {
            return if directory {
                win_symlink::create_directory_symlink_or_junction(target, link).map(drop)
            } else {
                win_symlink::create_file_symlink(target, link)
            };
        };
        let (new, kind) = if directory {
            (New::Directory, Kind::Directory)
        } else {
            (New::File, Kind::NotDirectory)
        };
        let entry = win_at::create(&parent, &name, new)?;
        let made = match win_symlink::make_symlink(&entry, target) {
            // The entry is ours and open for writing, so a refusal is about the
            // right. A share names it in its own way.
            Err(error) if is_refusal(&error) => {
                if directory {
                    win_symlink::make_junction(&entry, target)
                } else {
                    Err(io::Error::from_raw_os_error(
                        ERROR_PRIVILEGE_NOT_HELD.cast_signed(),
                    ))
                }
            }
            made => made,
        };
        drop(entry);
        if made.is_err() {
            let _ = win_at::remove(&parent, &name, kind);
        }
        made
    }

    fn is_refusal(error: &io::Error) -> bool {
        [ERROR_PRIVILEGE_NOT_HELD, ERROR_ACCESS_DENIED]
            .map(|code| Some(code.cast_signed()))
            .contains(&error.raw_os_error())
    }

    /// [`std::fs::rename`].
    ///
    /// # Errors
    ///
    /// As [`remove_file`]; a mounted folder is neither moved nor replaced.
    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let (parent, name) = win_held_dir::place(from, ParentLink::Followed)?;
        let entry = win_at::open(&parent, &name, DELETE | FILE_READ_ATTRIBUTES)?;
        let found = entry.metadata()?;
        win_at::refuse_mounted(&entry, &found)?;
        let (parent, name) = win_held_dir::place(to, ParentLink::Followed)?;
        // Only a directory can take the place of another.
        if found.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            match win_at::open(&parent, &name, FILE_READ_ATTRIBUTES) {
                Ok(replaced) => win_at::refuse_mounted(&replaced, &replaced.metadata()?)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if found.is_dir() {
            win_held_dir::release_linked();
        }
        win_at::rename(&entry, &parent, &name)
    }

    /// Gives the finished temporary file `temp` its final name `path`, and
    /// replaces a file there.
    ///
    /// # Errors
    ///
    /// As [`remove_file`]. Where no destination was entered, a parent directory
    /// that is a link is refused as well. `PermissionDenied` when `temp` is a
    /// link by now.
    pub fn commit(temp: &Path, path: &Path) -> io::Result<()> {
        let (_, _, staged) = open_temp(temp, DELETE | FILE_READ_ATTRIBUTES)?;
        let (parent, name) = win_held_dir::place(path, ParentLink::Refused)?;
        win_at::rename(&staged, &parent, &name)
    }

    /// [`commit`] across volumes: removes what has the name `path`, copies the
    /// data of `temp` there and removes `temp`.
    ///
    /// A copy that fails leaves no file. It is created like `temp`
    /// ([`create_new_like`]); the other attributes are the caller's to set.
    /// `false` when `temp` is encrypted and the copy is not.
    ///
    /// upstream: `rsync-3.5.2/util1.c:636-663` `robust_rename()` - `copy_file()`
    /// clears the name first, and the result of the last unlink is not used.
    ///
    /// # Errors
    ///
    /// As [`commit`].
    pub fn commit_by_copy(temp: &Path, path: &Path) -> io::Result<bool> {
        copy_over(temp, path, ParentLink::Refused)
    }

    /// [`commit_by_copy`] into a directory that the user named, such as a
    /// `--partial-dir`: a link in its path is followed. Below the destination
    /// both are the same.
    ///
    /// # Errors
    ///
    /// As [`commit`].
    pub fn move_by_copy(temp: &Path, path: &Path) -> io::Result<bool> {
        copy_over(temp, path, ParentLink::Followed)
    }

    fn copy_over(temp: &Path, path: &Path, parent: ParentLink) -> io::Result<bool> {
        let (above_temp, temp_name, staged) = open_temp(temp, FILE_GENERIC_READ)?;
        let staged = win_at::content(staged, || {
            win_at::open_through(&above_temp, &temp_name, FILE_GENERIC_READ)
        })?;
        let (parent, name) = win_held_dir::place(path, parent)?;
        match win_at::remove(&parent, &name, Kind::NotDirectory) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let found = staged.metadata()?;
        let made = win_at::create_like(&parent, &name, &found)?;
        let kept = !is_encrypted(&found) || made.metadata().is_ok_and(|made| is_encrypted(&made));
        let copied = crate::copy_file_range::copy_file_contents(&staged, &made, found.len());
        drop(made);
        if let Err(error) = copied {
            let _ = win_at::remove(&parent, &name, Kind::NotDirectory);
            return Err(error);
        }
        drop(staged);
        let _ = win_at::remove(&above_temp, &temp_name, Kind::NotDirectory);
        Ok(kept)
    }

    /// Opens `temp` itself. The `--temp-dir` is the user's, so a link in its
    /// path is followed.
    fn open_temp(temp: &Path, access: u32) -> io::Result<(Arc<File>, Leaf, File)> {
        let (parent, name) = win_held_dir::place(temp, ParentLink::Followed)?;
        let staged = win_at::open(&parent, &name, access)?;
        if staged.metadata()?.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to commit: temp file resolved to a reparse point",
            ));
        }
        Ok((parent, name, staged))
    }
}

#[cfg(all(test, windows))]
mod tests;
