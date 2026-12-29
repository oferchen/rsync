//! A directory entered once and held open, where upstream calls `chdir()`.
//!
//! Upstream's sender changes into an operand's directory and then names every
//! entry relative to it, so a directory replaced afterwards does not redirect
//! what it does there. This process never changes its working directory; it
//! holds the directory's descriptor and names an entry beneath it instead.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use rustix::fs::Mode;

use crate::confinement::PathKind;
use crate::files_from_walk::check_still_named;
use crate::owner_walk::{
    WalkBase, enter_confined_dir, owner_trusted_parent_from, traversal_dir_flags, walk_openat,
};

/// A directory the session has entered.
#[derive(Debug)]
pub struct EnteredDir {
    dir: OwnedFd,
    /// The physical path it was entered at, known under `--confine-root`.
    physical: Option<PathBuf>,
}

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
    /// - `util1.c:1573-1577` `change_dir()` - the plain `chdir()`
    pub fn enter(path: &Path) -> io::Result<Self> {
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        if crate::confinement::session_local_confine_root().is_none() {
            return Self::from_descriptor(crate::secure_dir::open_trusted_dir(path)?);
        }
        let (dir, physical) = enter_confined_dir(path)?;
        Ok(Self {
            physical,
            ..Self::from_descriptor(dir)?
        })
    }

    /// Wraps an already-resolved directory. The descriptor may have been
    /// opened by location only, which needs no permission on the directory
    /// itself; the lookup of `.` asks for the search permission `chdir()` and
    /// `fchdir()` ask for.
    pub(crate) fn from_descriptor(dir: OwnedFd) -> io::Result<Self> {
        rustix::fs::statat(&dir, ".", rustix::fs::AtFlags::empty())?;
        Ok(Self {
            dir,
            physical: None,
        })
    }

    /// The parent directory and leaf name of `relative`, resolved beneath the
    /// held directory; see [`source_parent_beneath`].
    ///
    /// # Errors
    ///
    /// As [`source_parent_beneath`].
    pub fn parent_of(&self, relative: &Path) -> io::Result<(OwnedFd, OsString)> {
        source_parent_beneath(self.dir.as_fd(), relative)
    }

    /// The parent directory and leaf name of `relative`, for reading what was
    /// listed. Unlike [`Self::parent_of`] it follows every symlink that stays
    /// beneath the held directory. Under `--confine-root` a symlink may also
    /// lead out of that directory, as long as it stays inside the root. The
    /// ownership walk then resolves `relative`, from the held directory too.
    ///
    /// That walk computes where a `..` leads from the path the directory was
    /// entered at, so its result counts only while that path still names it.
    ///
    /// # Errors
    ///
    /// As [`Self::parent_of`], with `ELOOP` for a symlink that leaves the root
    /// or has an untrusted owner, and for one that leaves a directory that was
    /// moved.
    ///
    /// # Upstream Reference
    ///
    /// - `xattrs.c:200-203` `get_xattr_data()` - follows every
    ///   directory symlink from the directory the sender is in
    pub fn parent_in_root(&self, relative: &Path) -> io::Result<(OwnedFd, OsString)> {
        let beneath = parent_with(self.dir.as_fd(), relative, crate::dir_sandbox::walk_beneath);
        match (beneath, &self.physical) {
            (Err(error), Some(physical)) if error.raw_os_error() == Some(libc::ELOOP) => {
                let base = WalkBase {
                    dir: self.dir.as_fd(),
                    physical,
                };
                let parent = owner_trusted_parent_from(relative, PathKind::Confined, Some(&base))?;
                check_still_named(physical, &self.dir)?;
                Ok(parent)
            }
            (beneath, _) => beneath,
        }
    }

    /// A path that names `relative` beneath the held directory, valid while
    /// `self` lives; `None` when the platform has no such spelling (see
    /// [`descriptor_path`]).
    #[must_use]
    pub fn path_of(&self, relative: &Path) -> Option<PathBuf> {
        descriptor_path(self.dir.as_fd(), relative)
    }
}

/// Resolves the parent directory of the source entry `relative` beneath `dir`,
/// for a re-stat and an unlink that must name the same directory entry.
///
/// The parent is resolved one component at a time. A directory symlink that
/// stays beneath the directory it is in is followed, and one that leaves that
/// directory is refused, even when it leads to another place beneath `dir`.
/// With the insecure-links opt-out every symlink is followed, still starting at
/// `dir`.
///
/// # Errors
///
/// `ELOOP` for a refused symlink, `EINVAL` for a `relative` that names no
/// entry, otherwise the errno of the failing component.
///
/// # Upstream Reference
///
/// - `sender.c:106-159` `secure_sender_parent_fd()` - the opt-out
///   and the non-daemon walk from the working directory
/// - `syscall.c:4238-4325` `dpc_dir_fd()`
pub fn source_parent_beneath(
    dir: BorrowedFd<'_>,
    relative: &Path,
) -> io::Result<(OwnedFd, OsString)> {
    parent_with(dir, relative, walk_each_beneath)
}

/// [`source_parent_beneath`] for an absolute `--relative` name: one walk from
/// `/`, in which an absolute symlink target is refused.
///
/// # Errors
///
/// As [`source_parent_beneath`]; `ELOOP` under a non-daemon `--confine-root`
/// other than `/`.
///
/// # Upstream Reference
///
/// - `sender.c:127-146` `secure_relative_dirfd("/", rel)`
pub fn absolute_source_parent(path: &Path) -> io::Result<(OwnedFd, OsString)> {
    let root = EnteredDir::enter(Path::new("/"))?;
    parent_with(
        root.dir.as_fd(),
        path.strip_prefix("/").unwrap_or(path),
        crate::dir_sandbox::walk_beneath,
    )
}

fn parent_with(
    dir: BorrowedFd<'_>,
    relative: &Path,
    walk: fn(BorrowedFd<'_>, &Path) -> io::Result<OwnedFd>,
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
        walk(dir, parent)?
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

/// Spells `relative` beneath `fd` as a path, for calls that accept only a
/// path. The caller keeps `fd` open while the path is in use, so the number
/// cannot be reused under it.
///
/// On Linux that is the descriptor's `/proc/self/fd/N` magic link joined with
/// `relative`, which the kernel resolves as it would `relative` from `fd`.
/// `None` for an absolute `relative`, when `/proc` is not mounted (a chroot
/// without it), and on a Unix without `/proc/self/fd`.
#[must_use]
pub fn descriptor_path(fd: BorrowedFd<'_>, relative: &Path) -> Option<PathBuf> {
    static PROC_FD_MOUNTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !cfg!(target_os = "linux")
        || relative.is_absolute()
        || !*PROC_FD_MOUNTED.get_or_init(|| Path::new("/proc/self/fd").is_dir())
    {
        return None;
    }
    Some(PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd())).join(relative))
}

/// Names upstream's directory cache holds (`DPC_MAXDEPTH`); it does not count
/// `.`.
const HELD_COMPONENTS: usize = 64;

/// Opens the directory `path` beneath `dir`, each component beneath the one
/// before it.
///
/// A path of more than [`HELD_COMPONENTS`] is resolved in one walk, in which a
/// symlink may lead anywhere beneath `dir`.
///
/// upstream: `syscall.c:4239-4325` `dpc_dir_fd()`, and
/// `sender.c:153-158` for a path it does not hold.
fn walk_each_beneath(dir: BorrowedFd<'_>, path: &Path) -> io::Result<OwnedFd> {
    let names = || path.components().filter(|part| *part != Component::CurDir);
    if names().count() > HELD_COMPONENTS {
        return crate::dir_sandbox::walk_beneath(dir, path);
    }
    let mut held: Option<OwnedFd> = None;
    for component in names() {
        let at = held.as_ref().map_or(dir, AsFd::as_fd);
        held = Some(crate::dir_sandbox::walk_beneath(
            at,
            Path::new(component.as_os_str()),
        )?);
    }
    held.map_or_else(|| dir.try_clone_to_owned(), Ok)
}

#[cfg(test)]
mod tests {
    use super::EnteredDir;
    use crate::confinement::{LocalInsecureLinks, install_local_session};
    use std::fs;
    use std::os::fd::AsFd;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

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

    /// WHY: `op/sub/up` leads to a directory that is not part of `op/sub`. The
    /// entry was copied from there, but it is not this operand's to remove.
    #[test]
    fn a_link_leaving_its_own_directory_is_refused_beneath_the_held_one() {
        let tmp = two_trees();
        let op = tmp.path().join("op");
        fs::create_dir(op.join("beside")).expect("mkdir");
        fs::write(op.join("beside/f"), "beside").expect("write");
        symlink("../beside", op.join("sub/up")).expect("link up");
        let held = EnteredDir::enter(&op).expect("enter op");

        let error = unlink(&held, "sub/up/f").expect_err("the link leaves sub");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        assert!(op.join("beside/f").exists());
    }

    /// WHY: removing is stricter than reading. The attributes of an entry that
    /// was listed through such a link are still sent.
    ///
    /// upstream: xattrs.c get_xattr_data() follows every directory symlink
    #[test]
    fn a_link_leaving_its_own_directory_is_followed_for_reading() {
        let tmp = two_trees();
        let op = tmp.path().join("op");
        fs::create_dir(op.join("beside")).expect("mkdir");
        symlink("../beside", op.join("sub/up")).expect("link up");
        let held = EnteredDir::enter(&op).expect("enter op");

        let (parent, leaf) = held
            .parent_in_root(Path::new("sub/up/f"))
            .expect("the link stays beneath op");
        assert_eq!(leaf, "f");
        let found = rustix::fs::fstat(&parent).expect("stat parent").st_ino;
        let beside = rustix::fs::stat(op.join("beside")).expect("stat").st_ino;
        assert_eq!(found, beside);
    }

    /// WHY: a parent of up to 64 names is resolved one name at a time and a
    /// longer one in a single walk, and a leading `.` is not a name.
    ///
    /// upstream: `syscall.c:4239-4325` `dpc_dir_fd()`
    #[test]
    fn a_long_parent_is_resolved_in_one_walk() {
        let tmp = test_support::create_tempdir();
        let held = EnteredDir::enter(tmp.path()).expect("enter");
        for (names, removed) in [(64, false), (65, true)] {
            let above = tmp.path().join(vec!["d"; names - 1].join("/"));
            fs::create_dir_all(&above).expect("mkdir");
            let beside = above.join("../beside");
            fs::create_dir(&beside).expect("mkdir");
            fs::write(beside.join("f"), "f").expect("write");
            symlink("../beside", above.join("up")).expect("link up");

            let name = format!("./{}/up/f", vec!["d"; names - 1].join("/"));
            assert_eq!(unlink(&held, &name).is_ok(), removed, "{names} names");
            assert_eq!(beside.join("f").exists(), !removed, "{names} names");
        }
    }

    /// WHY: an absolute name starts at `/`, which lies outside every other
    /// confinement root, so nothing may be removed by it.
    #[test]
    fn an_absolute_name_is_refused_under_a_confine_root() {
        let tmp = two_trees();
        let root = tmp.path().canonicalize().expect("physical path").join("op");
        super::absolute_source_parent(&root.join("f")).expect("no confinement root");
        install_local_session(LocalInsecureLinks::default(), Some(root.clone()));
        let error = super::absolute_source_parent(&root.join("f")).expect_err("starts outside");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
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

    /// WHY: `--confine-root` limits a read to the root, not to the operand, and
    /// a directory that was moved can no longer tell where `..` leads.
    #[test]
    fn a_link_out_of_the_held_directory_is_followed_inside_the_root() {
        let tmp = two_trees();
        let base = tmp.path().canonicalize().expect("physical path");
        let root = base.join("root");
        fs::create_dir(&root).expect("mkdir root");
        fs::rename(base.join("op"), root.join("op")).expect("move op into the root");
        fs::create_dir_all(root.join("other/sub")).expect("mkdir other");
        fs::write(root.join("other/sub/f"), "other").expect("write other");
        install_local_session(LocalInsecureLinks::default(), Some(root.clone()));
        let op = root.join("op");
        let links: [(&str, PathBuf); 4] = [
            ("relative", "../other/sub".into()),
            ("absolute", root.join("other/sub")),
            ("leaving", "../../outside/sub".into()),
            ("leaving-absolute", base.join("outside/sub")),
        ];
        for (link, target) in links {
            symlink(target, op.join(link)).expect("symlink");
        }
        let held = EnteredDir::enter(&op).expect("enter op");
        let read = |name: &str| -> std::io::Result<String> {
            let (parent, leaf) = held.parent_in_root(&Path::new(name).join("f"))?;
            let file = crate::openat(parent.as_fd(), &leaf, libc::O_RDONLY, 0)?;
            std::io::read_to_string(file)
        };
        let refused = |name: &str| read(name).expect_err(name).raw_os_error() == Some(libc::ELOOP);

        assert_eq!(read("sub").expect("inside op"), "op");
        assert_eq!(read("relative").expect("inside the root"), "other");
        assert_eq!(read("absolute").expect("inside the root"), "other");
        assert!(refused("leaving") && refused("leaving-absolute"));

        fs::rename(&op, base.join("moved")).expect("move op out of the root");
        fs::create_dir_all(base.join("other/sub")).expect("mkdir beside the root");
        fs::write(base.join("other/sub/f"), "outside").expect("write");
        symlink("other", &op).expect("replace op");
        assert_eq!(read("sub").expect("still the entered directory"), "op");
        assert!(refused("relative"), "`..` now leads out of the root");
    }

    /// WHY: an entry is read where the operand was entered, not where its name
    /// leads later.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_path_reads_beneath_the_directory_that_was_entered() {
        let tmp = test_support::create_tempdir();
        for (dir, text) in [("op", "inside"), ("outside", "outside")] {
            fs::create_dir(tmp.path().join(dir)).expect("mkdir");
            fs::write(tmp.path().join(dir).join("f"), text).expect("write f");
        }
        let op = tmp.path().join("op");
        let held = EnteredDir::enter(&op).expect("enter op");
        fs::rename(&op, tmp.path().join("moved")).expect("move op away");
        symlink("outside", &op).expect("replace op");

        let read = |dir: &EnteredDir| {
            fs::read_to_string(dir.path_of(Path::new("f")).expect("/proc is mounted"))
                .expect("read f")
        };
        assert_eq!(read(&held), "inside");
        assert_eq!(
            read(&EnteredDir::enter(&op).expect("enter again")),
            "outside"
        );
        assert_eq!(held.path_of(Path::new("/etc")), None, "not beneath it");
    }

    /// WHY: a program the session starts must not inherit the directory.
    #[test]
    fn the_descriptor_is_close_on_exec() {
        let tmp = test_support::create_tempdir();
        let plain = EnteredDir::enter(tmp.path()).expect("enter");
        let confined = crate::ConfinedSourceRoot::new(tmp.path().to_path_buf());
        fs::create_dir(tmp.path().join("sub")).expect("mkdir sub");
        for held in [
            plain,
            confined.enter_dir(Path::new("")).expect("enter the root"),
            confined.enter_dir(Path::new("sub")).expect("enter sub"),
        ] {
            let flags = rustix::io::fcntl_getfd(&held.dir).expect("F_GETFD");
            assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
        }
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
