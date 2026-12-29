//! Ownership-walk resolution for a sender's `--files-from` entries.
//!
//! The `--files-from` source base is operator-selected, but every entry in the
//! list may not be: the list can come from the peer or from a file another user
//! controls. Upstream therefore resolves each entry with the ownership walk -
//! follow a symlink owned by uid 0 or the euid, refuse any other - and, under
//! `--confine-root`, refuses an entry whose resolved path lands outside the
//! root. A trusted-owned in-tree symlink pointing OUTSIDE the root is the case
//! the ownership rule alone lets through; the confinement judgement closes it.
//!
//! Every walk starts at the held base directory, the way upstream's walk starts
//! at the directory its sender `chdir`ed into, so the base itself is followed
//! as the operator named it and only the entry's own components are judged.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/syscall.c:149` `filesfrom_owner_walk_active()` - the gate.
//! - `rsync-3.5.2/flist.c:403-436` `filesfrom_link_stat()` - the entry stat.
//! - `rsync-3.5.2/flist.c:2273-2276` `secure_opendir()` - the directory scan.
//! - `rsync-3.5.2/syscall.c:3685-3708` `do_open_checklinks()` - the content open.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};

use crate::confinement::PathKind;
use crate::owner_walk::{WalkBase, owner_walk_open_tracked, traversal_dir_flags, walk_openat};

/// A `--files-from` base directory held open for the entries resolved beneath
/// it.
#[derive(Debug)]
pub struct FilesFromBase {
    /// The base as the operand spells it; entries are named relative to it.
    path: PathBuf,
    /// Its physical absolute path, the confinement tracker's seed.
    physical: PathBuf,
    /// The held base directory every walk starts from.
    dir: OwnedFd,
}

impl FilesFromBase {
    /// Open the base directory, following symlinks the way upstream's
    /// `chdir()` into it does.
    ///
    /// Under a confinement root the entries are judged by the physical path, so
    /// the held directory has to be the one that path names. The physical path
    /// contains no symlink; one found while opening it was put there since, and
    /// the base is refused.
    ///
    /// # Errors
    ///
    /// The `canonicalize` or `openat` error for the base; `ELOOP` or `ENOTDIR`
    /// when a component became a symlink in between.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/syscall.c:449-462` `ona_open()` - `getcwd()` after the
    ///   `chdir()`, so upstream's path always is that of the directory it is in.
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with(path, || {})
    }

    /// [`Self::open`], with `resolved` run between the two steps.
    fn open_with(path: &Path, resolved: impl FnOnce()) -> io::Result<Self> {
        let physical = std::fs::canonicalize(path)?;
        resolved();
        let dir = if crate::confinement::session_confinement_root().is_some() {
            open_physical(&physical)?
        } else {
            walk_openat(
                rustix::fs::CWD,
                physical.as_os_str(),
                traversal_dir_flags(),
                Mode::empty(),
            )?
        };
        Ok(Self {
            path: path.to_path_buf(),
            physical,
            dir,
        })
    }

    /// Enter the directory part of a list line.
    ///
    /// As [`Self::open`], and like `chdir()` it needs search permission. Where
    /// the directory lies is judged by [`Self::dot_metadata`], not here.
    ///
    /// # Errors
    ///
    /// As [`Self::open`], plus the error of looking up `.` in the directory.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/util1.c:1394` `change_dir()` - a sender that is no daemon
    ///   takes the plain `chdir()`.
    pub fn enter(dir: &Path) -> io::Result<Self> {
        let entered = Self::open(dir)?;
        crate::fstatat_follow(entered.dir.as_fd(), OsStr::new("."))?;
        Ok(entered)
    }

    /// The attributes of the held directory itself, as upstream's stat of `.`
    /// reads them after its `chdir()`.
    ///
    /// They come from the descriptor: the path may end in a symlink to it.
    ///
    /// # Errors
    ///
    /// `ELOOP` when the directory lies outside the confinement root; otherwise
    /// the stat's errno.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/flist.c:403-436` `filesfrom_link_stat()` of `.`
    /// - `rsync-3.5.2/syscall.c:449-462` `ona_open()` - `getcwd()` is judged
    pub fn dot_metadata(&self) -> io::Result<crate::EntryMetadata> {
        let (dir, dot) = self.parent(Path::new(""))?;
        crate::fstatat_follow(dir.as_fd(), &dot).map(crate::EntryMetadata::At)
    }

    /// The base path this handle was opened for, as the operand spells it.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The part of `path` below the base, which is what the walk resolves.
    fn entry<'a>(&self, path: &'a Path) -> &'a Path {
        path.strip_prefix(&self.path).unwrap_or(path)
    }

    /// Refuses a base that its physical path no longer names.
    ///
    /// The entries are judged by that path, so a base moved out of the
    /// confinement root would still look inside. One moved within the root is
    /// refused too. Without a root nothing is judged and nothing is checked.
    ///
    /// upstream: `rsync-3.5.2/syscall.c:449-462` `ona_open()` reads `getcwd()`
    /// for every walk, and refuses the entry once that is outside.
    fn check_still_named(&self) -> io::Result<()> {
        if crate::confinement::session_confinement_root().is_none() {
            return Ok(());
        }
        check_still_named(&self.physical, &self.dir)
    }

    /// Resolves `entry` from the held base. Every use of the base comes through
    /// here.
    fn walk(&self, entry: &Path, flags: OFlags) -> io::Result<(OwnedFd, Option<PathBuf>)> {
        self.check_still_named()?;
        let base = WalkBase {
            dir: self.dir.as_fd(),
            physical: &self.physical,
        };
        let mut resolved = None;
        let fd = owner_walk_open_tracked(
            entry,
            flags,
            Mode::empty(),
            PathKind::Confined,
            Some(&base),
            &mut resolved,
        )?;
        Ok((fd, resolved))
    }

    /// Open the parent of `entry` through the walk and judge the leaf's
    /// would-be absolute path against the confinement root.
    ///
    /// upstream: `rsync-3.5.2/syscall.c:773-806` `owner_walk_parent()`.
    fn parent(&self, entry: &Path) -> io::Result<(OwnedFd, OsString)> {
        // The base itself (an entry such as `dir/./`) is the leaf `.` of an
        // empty parent, as upstream's `strrchr()` split makes it.
        let (parent, leaf) = match entry.file_name() {
            Some(leaf) => (
                entry.parent().unwrap_or_else(|| Path::new("")),
                OsString::from(leaf),
            ),
            None if entry.as_os_str().is_empty() || entry == Path::new(".") => {
                (Path::new(""), OsString::from("."))
            }
            None => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        };
        let (dirfd, parent_abs) = self.walk(parent, traversal_dir_flags())?;
        if let Some(abs) = parent_abs
            && crate::confinement::outside_session_root(
                &abs.join(&leaf),
                PathKind::Confined,
                crate::confinement::Arrival::Final,
            )
        {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        Ok((dirfd, leaf))
    }

    /// The parent directory and leaf name of a list entry, for a removal
    /// relative to that directory.
    ///
    /// upstream: `rsync-3.5.2/sender.c:112-113` `secure_sender_parent_fd()` -
    /// `if (filesfrom_owner_walk_active()) return owner_walk_parent(...)`.
    ///
    /// # Errors
    ///
    /// As [`Self::symlink_metadata`].
    pub fn parent_of(&self, path: &Path) -> io::Result<(OwnedFd, OsString)> {
        self.parent(self.entry(path))
    }

    /// Stat a list entry the way upstream's sender does.
    ///
    /// The leaf is `lstat`ed through the walked parent. A leaf symlink is
    /// followed only when `follow_dirlinks` holds, and then through the walk
    /// itself, so a list-selected directory link is judged like any other
    /// path component. A follow that fails with `ENOENT`, `ENOTDIR` or
    /// `EACCES` keeps the symlink's own `lstat`, as upstream does.
    ///
    /// The entry is looked up once: one replaced meanwhile is reported as it
    /// was or as it is, never as missing.
    ///
    /// upstream: `rsync-3.5.2/flist.c:403-436` `filesfrom_link_stat()`.
    ///
    /// # Errors
    ///
    /// `ELOOP` when an untrusted-owned symlink is met or the entry resolves
    /// outside the confinement root; otherwise the walk's or the stat's errno.
    pub fn symlink_metadata(
        &self,
        path: &Path,
        follow_dirlinks: bool,
    ) -> io::Result<crate::EntryMetadata> {
        let entry = self.entry(path);
        let (parent, leaf) = self.parent(entry)?;
        let own = crate::fstatat_nofollow(parent.as_fd(), &leaf)?;
        if own.is_symlink()
            && follow_dirlinks
            && let Some(target) = self.followed(entry)?
        {
            return Ok(crate::EntryMetadata::Std(target));
        }
        Ok(crate::EntryMetadata::At(own))
    }

    /// [`Self::symlink_metadata`] as the [`Metadata`] the local copy works
    /// with.
    ///
    /// Linux and Android read it from a descriptor of the entry. Elsewhere no
    /// call yields one for every file type, so a stat by path must name the
    /// inode the walk reached, and an entry replaced in between reads as
    /// `NotFound`.
    ///
    /// # Errors
    ///
    /// As [`Self::symlink_metadata`].
    pub fn symlink_std_metadata(&self, path: &Path, follow_dirlinks: bool) -> io::Result<Metadata> {
        let entry = self.entry(path);
        let (parent, leaf) = self.parent(entry)?;
        let own = lstat_leaf(&parent, &leaf, path, entry.as_os_str().is_empty())?;
        if own.is_symlink()
            && follow_dirlinks
            && let Some(target) = self.followed(entry)?
        {
            return Ok(target);
        }
        Ok(own)
    }

    /// The directory a symlinked list entry leads to, or `None` when upstream
    /// keeps the symlink's own attributes.
    ///
    /// upstream: `rsync-3.5.2/flist.c:419-428`.
    fn followed(&self, entry: &Path) -> io::Result<Option<Metadata>> {
        match self.walk(entry, traversal_dir_flags()) {
            Ok((target, _)) => File::from(target).metadata().map(Some),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES)
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The target of a list entry that is a symlink, read through the walk.
    ///
    /// upstream: `rsync-3.5.2/flist.c:438-455` `filesfrom_readlink()`.
    ///
    /// # Errors
    ///
    /// As [`Self::symlink_metadata`], plus the `readlinkat` error.
    pub fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        let (parent, leaf) = self.parent(self.entry(path))?;
        crate::readlinkat(parent.as_fd(), &leaf)
    }

    /// Open a list entry's content: the parent through the walk, the leaf
    /// `O_NOFOLLOW`.
    ///
    /// upstream: `rsync-3.5.2/syscall.c:3691-3708` - the `files_from` arm of
    /// `do_open_checklinks()`.
    ///
    /// # Errors
    ///
    /// As [`Self::symlink_metadata`], plus `ELOOP` for a leaf symlink.
    pub fn open_read(&self, path: &Path, noatime: bool) -> io::Result<File> {
        let (parent, leaf) = self.parent(self.entry(path))?;
        crate::confined_open::open_source_leaf(parent.as_fd(), &leaf, noatime)
    }

    /// List a directory reached through a list entry.
    ///
    /// upstream: `rsync-3.5.2/flist.c:2273-2276` - `secure_opendir()` opens a
    /// `--files-from` directory with `open_no_attacker_symlinks(fbuf,
    /// O_RDONLY | O_DIRECTORY, 0)`.
    ///
    /// # Errors
    ///
    /// As [`Self::symlink_metadata`], plus the `readdir` setup error.
    pub fn read_dir(&self, path: &Path) -> io::Result<Vec<OsString>> {
        let (dir, _) = self.walk(self.entry(path), OFlags::RDONLY | OFlags::DIRECTORY)?;
        crate::confined_readdir::read_dir_names_owned(dir)
    }
}

/// Refuses with `ELOOP` a held directory that its physical path no longer names.
pub(crate) fn check_still_named(physical: &Path, dir: &OwnedFd) -> io::Result<()> {
    let moved = || io::Error::from_raw_os_error(libc::ELOOP);
    let named = open_physical(physical).map_err(|error| match error.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES) => moved(),
        _ => error,
    })?;
    let (named, held) = (rustix::fs::fstat(&named)?, rustix::fs::fstat(dir)?);
    if (named.st_dev, named.st_ino) == (held.st_dev, held.st_ino) {
        Ok(())
    } else {
        Err(moved())
    }
}

/// Open the directory a physical path names, refusing every symlink: such a
/// path contains none unless one was put there since it was resolved.
fn open_physical(physical: &Path) -> io::Result<OwnedFd> {
    let start = walk_openat(
        rustix::fs::CWD,
        OsStr::new("/"),
        traversal_dir_flags(),
        Mode::empty(),
    )?;
    let below = physical.strip_prefix("/").unwrap_or(physical);
    crate::dir_sandbox::open_dir_beneath_nofollow(start.as_fd(), below)
}

/// `lstat` of `leaf` in the walked directory `parent`, as a [`Metadata`].
#[cfg(any(target_os = "linux", target_os = "android"))]
fn lstat_leaf(parent: &OwnedFd, leaf: &OsStr, _path: &Path, _base: bool) -> io::Result<Metadata> {
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    File::from(walk_openat(parent.as_fd(), leaf, flags, Mode::empty())?).metadata()
}

/// `lstat` of `leaf` in the walked directory `parent`, as a [`Metadata`]: the
/// one of `path`, when it names the same inode.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn lstat_leaf(parent: &OwnedFd, leaf: &OsStr, path: &Path, base: bool) -> io::Result<Metadata> {
    use std::os::unix::fs::MetadataExt as _;
    let walked = crate::fstatat_nofollow(parent.as_fd(), leaf)?;
    // The base itself is `.` inside the directory it was entered as, while its
    // path may end in the symlink that led there.
    let named = if base {
        std::fs::metadata(path)?
    } else {
        std::fs::symlink_metadata(path)?
    };
    if (named.dev(), named.ino()) == (walked.dev(), walked.ino()) {
        Ok(named)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "files-from entry changed inode between the walk and the path stat",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::FilesFromBase;
    use crate::confinement::{LocalInsecureLinks, install_local_session};
    use std::fs;
    use std::os::fd::AsFd;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    /// `root/{src/f, up/src/f}` and `outside/{src/f}`, with `root` confining
    /// the session.
    fn confined() -> (tempfile::TempDir, PathBuf) {
        let tmp = test_support::create_tempdir();
        let top = tmp.path().canonicalize().expect("physical path");
        for dir in ["root/src", "root/up/src", "outside/src"] {
            fs::create_dir_all(top.join(dir)).expect("mkdir");
            fs::write(top.join(dir).join("f"), dir).expect("write");
        }
        install_local_session(LocalInsecureLinks::default(), Some(top.join("root")));
        (tmp, top)
    }

    /// Removes `f` below `base`, as the sender does with a source it has sent.
    fn remove_f(base: &FilesFromBase, path: &Path) -> std::io::Result<()> {
        let (parent, leaf) = base.parent_of(&path.join("f"))?;
        crate::unlinkat(parent.as_fd(), &leaf, crate::UnlinkFlags::File)
    }

    /// WHY: whoever may write inside the root can replace the base while it is
    /// entered. Holding the directory behind the new link under the old path
    /// makes every entry look inside, and a removal then deletes a file
    /// outside the root.
    #[test]
    fn a_base_replaced_while_it_is_entered_does_not_leave_the_root() {
        for (source, replaced, target) in [
            ("root/src", "root/src", "outside/src"),
            ("root/up/src", "root/up", "outside"),
        ] {
            let (_tmp, top) = confined();
            let source = top.join(source);
            let replaced = top.join(replaced);
            let base = FilesFromBase::open_with(&source, || {
                fs::rename(&replaced, top.join("root/moved")).expect("move the base away");
                symlink(top.join(target), &replaced).expect("link in its place");
            });
            let removed = base.as_ref().map(|base| remove_f(base, &source));
            assert!(
                top.join("outside/src/f").exists(),
                "{replaced:?}: a file outside the root was removed: {removed:?}"
            );
            assert!(base.is_err(), "{replaced:?}: the base must be refused");
        }
    }

    /// WHY: a base moved out of the root after it was entered is outside, and
    /// its files may no longer be listed, read or removed through it.
    #[test]
    fn a_base_moved_after_it_was_entered_is_refused() {
        for target in ["outside/moved", "root/elsewhere"] {
            let (_tmp, top) = confined();
            let source = top.join("root/src");
            let file = source.join("f");
            let base = FilesFromBase::open(&source).expect("enter the base");
            base.symlink_metadata(&file, false).expect("stat in place");
            base.open_read(&file, false).expect("open in place");
            assert_eq!(base.read_dir(&source).expect("list in place"), ["f"]);

            let moved = top.join(target);
            fs::rename(&source, &moved).expect("move the base");
            let removed = remove_f(&base, &source);
            assert!(
                moved.join("f").exists(),
                "{target}: a file of a moved base was removed: {removed:?}"
            );
            for (what, result) in [
                ("remove", removed),
                ("stat", base.symlink_metadata(&file, false).map(drop)),
                ("open", base.open_read(&file, false).map(drop)),
                ("list", base.read_dir(&source).map(drop)),
            ] {
                let error = result.expect_err(what);
                assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{target}: {what}");
            }

            fs::rename(&moved, &source).expect("move it back");
            remove_f(&base, &source).expect("remove in place");
            assert!(!file.exists());
        }
    }

    /// WHY: a new directory at the old name makes that name exist again, but the
    /// held base is still the one that was moved away. Only its inode tells the
    /// two apart: both are on the same device.
    #[test]
    fn a_moved_base_is_refused_when_a_new_directory_takes_its_name() {
        let (_tmp, top) = confined();
        let source = top.join("root/src");
        let file = source.join("f");
        let base = FilesFromBase::open(&source).expect("enter the base");

        let moved = top.join("outside/moved");
        fs::rename(&source, &moved).expect("move the base away");
        fs::create_dir(&source).expect("new directory at the old name");
        fs::write(&file, "new").expect("write");

        for (what, result) in [
            ("remove", remove_f(&base, &source)),
            ("stat", base.symlink_metadata(&file, false).map(drop)),
            ("open", base.open_read(&file, false).map(drop)),
            ("list", base.read_dir(&source).map(drop)),
        ] {
            let error = result.expect_err(what);
            assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{what}");
        }
        assert!(moved.join("f").exists(), "the moved base lost its file");
        assert!(file.exists(), "the new directory lost its file");
    }

    /// WHY: a program that replaces a listed file or directory while it is
    /// looked at must not make it missing. A second look by path did that, and
    /// looking there only would report what the new path leads to.
    #[test]
    fn a_path_that_leads_elsewhere_by_now_does_not_change_the_answer() {
        let (_tmp, top) = confined();
        install_local_session(LocalInsecureLinks::default(), None);
        let source = top.join("root/src");
        fs::create_dir(source.join("d")).expect("mkdir");
        fs::create_dir(top.join("outside/src/d")).expect("mkdir outside");
        symlink("d", source.join("l")).expect("symlink");
        symlink("d", top.join("outside/src/l")).expect("symlink outside");
        let base = FilesFromBase::open(&source).expect("enter the base");
        let inode = |path: &Path| {
            use std::os::unix::fs::MetadataExt as _;
            fs::symlink_metadata(path).expect("stat").ino()
        };
        let (file, dir) = (inode(&source.join("f")), inode(&source.join("d")));
        fs::rename(&source, top.join("root/moved")).expect("move the base");
        symlink(top.join("outside/src"), &source).expect("link in its place");
        for (name, follow, inode) in [("f", false, file), ("d", true, dir), ("l", true, dir)] {
            let path = source.join(name);
            let entry = base.symlink_metadata(&path, follow);
            assert_eq!(entry.expect(name).ino(), inode, "{name}");
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::MetadataExt as _;
                let entry = base.symlink_std_metadata(&path, follow);
                assert_eq!(entry.expect(name).ino(), inode, "{name}");
            }
        }
    }

    /// WHY: only a link that appeared in between is refused. The operator's own
    /// link to the base is followed, as `chdir()` follows it, and a parent that
    /// may be searched but not read does not stop it.
    #[test]
    fn a_link_to_the_base_and_a_search_only_parent_still_work() {
        let (_tmp, top) = confined();
        symlink("up/src", top.join("root/link")).expect("link");
        let up = top.join("root/up");
        if cfg!(target_os = "linux") {
            fs::set_permissions(&up, fs::Permissions::from_mode(0o311)).expect("chmod");
        }
        let link = top.join("root/link");
        let removed = FilesFromBase::open(&link).and_then(|base| remove_f(&base, &link));
        fs::set_permissions(&up, fs::Permissions::from_mode(0o755)).expect("restore mode");
        removed.expect("the base is entered");
        assert!(!up.join("src/f").exists());
        assert!(top.join("root/src/f").exists());
    }
}
