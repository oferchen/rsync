//! A directory entered once and held open, where upstream calls `chdir()`.
//!
//! Upstream's sender changes into an operand's directory and then names every
//! entry relative to it, so a directory replaced afterwards does not redirect
//! what it does there. This process never changes its working directory; it
//! holds the directory's descriptor and names an entry beneath it instead.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

use rustix::fs::Mode;

use crate::owner_walk::{enter_confined_dir, traversal_dir_flags, walk_openat};

/// The descriptor of a directory the session has entered.
#[derive(Debug)]
pub struct EnteredDir(OwnedFd);

impl EnteredDir {
    /// Enters `path` with ordinary symlink resolution. An empty `path` is the
    /// working directory.
    ///
    /// Under a non-daemon `--confine-root` the path goes through the ownership
    /// walk instead, and a directory outside the root is refused.
    ///
    /// # Errors
    ///
    /// As `chdir(2)`: `ENOENT`, `ENOTDIR`, `ELOOP`, or `EACCES` for a directory
    /// that may not be searched.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/util1.c:1451-1455` `change_dir()` - the plain `chdir()`
    pub fn enter(path: &Path) -> io::Result<Self> {
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        Self::from_descriptor(
            if crate::confinement::session_local_confine_root().is_some() {
                enter_confined_dir(path)?
            } else {
                crate::secure_dir::open_trusted_dir(path)?
            },
        )
    }

    /// Wraps an already-resolved directory. The descriptor may have been
    /// opened by location only, which needs no permission on the directory
    /// itself; the lookup of `.` asks for the search permission `chdir()` and
    /// `fchdir()` ask for.
    pub(crate) fn from_descriptor(fd: OwnedFd) -> io::Result<Self> {
        rustix::fs::statat(&fd, ".", rustix::fs::AtFlags::empty())?;
        Ok(Self(fd))
    }

    /// The parent directory and leaf name of `relative`, resolved beneath the
    /// held directory; see [`source_parent_beneath`].
    ///
    /// # Errors
    ///
    /// As [`source_parent_beneath`].
    pub fn parent_of(&self, relative: &Path) -> io::Result<(OwnedFd, OsString)> {
        source_parent_beneath(self.0.as_fd(), relative)
    }
}

/// Resolves the parent directory of the source entry `relative` beneath `dir`,
/// for a re-stat and an unlink that must name the same directory entry.
///
/// A directory symlink that stays beneath `dir` is followed and one that
/// leaves it is refused. With the insecure-links opt-out every symlink is
/// followed, still starting at `dir`.
///
/// # Errors
///
/// `ELOOP` for a symlink that leaves `dir`, `EINVAL` for a `relative` that
/// names no entry, otherwise the errno of the failing component.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/sender.c:103-156` `secure_sender_parent_fd()` - the opt-out
///   and the non-daemon walk from the working directory
/// - `rsync-3.5.2/syscall.c:3812-3884` `dpc_dir_fd()`
pub fn source_parent_beneath(
    dir: BorrowedFd<'_>,
    relative: &Path,
) -> io::Result<(OwnedFd, OsString)> {
    let leaf = relative
        .file_name()
        .map(OsStr::to_os_string)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    if parent.is_absolute() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let parent = if !crate::confinement::session_optout_allowed() {
        crate::dir_sandbox::walk_beneath(dir, parent)?
    } else if parent.as_os_str().is_empty() {
        dir.try_clone_to_owned()?
    } else {
        walk_openat(
            dir,
            parent.as_os_str(),
            traversal_dir_flags(),
            Mode::empty(),
        )?
    };
    Ok((parent, leaf))
}

#[cfg(test)]
mod tests {
    use super::EnteredDir;
    use crate::confinement::{LocalInsecureLinks, install_local_session};
    use std::fs;
    use std::os::fd::AsFd;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    fn unlink(dir: &EnteredDir, name: &str) -> std::io::Result<()> {
        let (parent, leaf) = dir.parent_of(Path::new(name))?;
        crate::unlinkat(parent.as_fd(), &leaf, crate::UnlinkFlags::File)
    }

    /// `op/{f,sub/f}` and `outside/{f,sub/f}`.
    fn two_trees() -> tempfile::TempDir {
        let tmp = test_support::create_tempdir();
        for dir in ["op", "outside"] {
            fs::create_dir_all(tmp.path().join(dir).join("sub")).expect("mkdir");
            for name in ["f", "sub/f"] {
                fs::write(tmp.path().join(dir).join(name), dir).expect("write");
            }
        }
        tmp
    }

    /// WHY: an entry is removed where the operand was entered, not where its
    /// name leads later; the second tree was never sent.
    #[test]
    fn a_replaced_directory_is_still_the_one_entered() {
        let tmp = two_trees();
        let op = tmp.path().join("op");
        let held = EnteredDir::enter(&op).expect("enter op");
        fs::rename(&op, tmp.path().join("moved")).expect("move op away");
        symlink("outside", &op).expect("replace op");

        for name in ["f", "sub/f"] {
            unlink(&held, name).expect("unlink beneath the held directory");
            assert!(!tmp.path().join("moved").join(name).exists(), "{name}");
            assert!(tmp.path().join("outside").join(name).exists(), "{name}");
        }
    }

    /// WHY: a directory below the operand can be replaced too. Only the
    /// opt-out follows a link that leaves the operand.
    #[test]
    fn a_link_leaving_the_held_directory_needs_the_opt_out() {
        let tmp = two_trees();
        let op = tmp.path().join("op");
        fs::rename(op.join("sub"), op.join("real")).expect("move sub away");
        symlink("../outside/sub", op.join("sub")).expect("leaving link");
        symlink("real", op.join("inner")).expect("in-tree link");
        let held = EnteredDir::enter(&op).expect("enter op");

        let error = unlink(&held, "sub/f").expect_err("the link leaves op");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        assert!(tmp.path().join("outside/sub/f").exists());
        unlink(&held, "inner/f").expect("an in-tree link is followed");
        assert!(!op.join("real/f").exists());

        install_local_session(LocalInsecureLinks::from_local_flag(true), None);
        unlink(&held, "sub/f").expect("the opt-out follows the link");
        assert!(!tmp.path().join("outside/sub/f").exists());
    }

    /// WHY: `--confine-root` bounds what a wrapped server may touch, and
    /// entering an operand again must not leave it.
    #[test]
    fn a_directory_outside_the_confine_root_is_not_entered() {
        let tmp = two_trees();
        let root = tmp.path().canonicalize().expect("physical path").join("op");
        install_local_session(LocalInsecureLinks::default(), Some(root.clone()));
        symlink("../outside", root.join("link")).expect("leaving link");
        EnteredDir::enter(&root.join("sub")).expect("inside the root");
        let error = EnteredDir::enter(&root.join("link")).expect_err("outside the root");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    /// WHY: a child started while an operand is held must not inherit it.
    #[test]
    fn the_descriptor_is_closed_on_exec() {
        let tmp = two_trees();
        let held = EnteredDir::enter(tmp.path()).expect("enter");
        let flags = rustix::io::fcntl_getfd(&held.0).expect("F_GETFD");
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
    }

    /// WHY: `chdir()` refuses a directory without search permission, while
    /// opening it by location does not.
    #[test]
    fn a_directory_without_search_permission_is_refused() {
        let tmp = test_support::create_tempdir();
        let op = tmp.path().join("op");
        fs::create_dir(&op).expect("mkdir");
        fs::set_permissions(&op, fs::Permissions::from_mode(0o600)).expect("chmod");
        let entered = EnteredDir::enter(&op);
        fs::set_permissions(&op, fs::Permissions::from_mode(0o700)).expect("restore mode");
        match entered {
            Ok(_) => assert!(rustix::process::geteuid().is_root(), "only root may enter"),
            Err(error) => assert_eq!(error.raw_os_error(), Some(libc::EACCES)),
        }
    }
}
