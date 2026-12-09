//! The operator-named destination root, pinned once like upstream's cwd.

use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::sync::{Arc, OnceLock};

/// The destination operand the operator named, shared by every metadata apply
/// of one transfer.
///
/// Upstream enters the destination exactly once with `change_dir()`
/// (`main.c` `get_local_name()`) and resolves every entry relative to that
/// cwd, so the operator's path is resolved once and every later syscall is
/// anchored on the directory it reached. This carries the same pin: the root
/// directory is opened on first use and the descriptor is reused for the rest
/// of the transfer, so the per-entry cost is one `openat` beneath it rather
/// than a fresh walk of the whole operator path.
///
/// The root is opened lazily because a local copy may create it: by the time
/// any entry below it has metadata applied, it exists.
#[derive(Debug)]
pub struct DestinationRoot {
    path: PathBuf,
    /// The daemon module that `path` lies beneath, when a daemon serves it.
    #[cfg(unix)]
    module_root: Option<PathBuf>,
    #[cfg(unix)]
    anchor: OnceLock<OwnedFd>,
    /// The directory below the root the current run of entries lives in,
    /// held so consecutive applies in it do not re-resolve it.
    #[cfg(unix)]
    held: Arc<fast_io::HeldDir>,
}

impl DestinationRoot {
    /// Records `path` as the operator's destination root; nothing is opened yet.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            #[cfg(unix)]
            module_root: None,
            #[cfg(unix)]
            anchor: OnceLock::new(),
            #[cfg(unix)]
            held: Arc::new(fast_io::HeldDir::new()),
        }
    }

    /// Records `path`, a destination beneath the daemon module `module_root`.
    ///
    /// The operator named only the module; the remainder of `path` came from
    /// the peer, so it is entered beneath the module rather than trusted.
    /// upstream: util1.c change_dir() - a daemon enters the peer's relative
    /// destination through secure_relative_dirfd() from the module root.
    #[must_use]
    pub fn served(path: PathBuf, module_root: PathBuf) -> Self {
        #[cfg(unix)]
        return Self {
            module_root: Some(module_root),
            ..Self::new(path)
        };
        #[cfg(not(unix))]
        {
            drop(module_root);
            Self::new(path)
        }
    }

    /// Resolves held directories through `held` instead of a private cache.
    ///
    /// The receiver hands in its destination sandbox's cache: both resolve
    /// the same root-relative parents beneath the same pinned root, so
    /// sharing it opens each parent once rather than once per consumer.
    /// upstream: `syscall.c:3926-3939` `held_dfd_for()` - one held parent
    /// serves every per-entry operation.
    #[cfg(unix)]
    #[must_use]
    pub fn sharing_held(mut self, held: Arc<fast_io::HeldDir>) -> Self {
        self.held = held;
        self
    }

    /// The destination operand as the operator spelled it.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The root directory, opened on first use through [`Self::open_dir`].
    ///
    /// A failed open is not cached, so it is reported again on the next call.
    #[cfg(unix)]
    pub(crate) fn anchor(&self) -> std::io::Result<BorrowedFd<'_>> {
        if let Some(fd) = self.anchor.get() {
            return Ok(fd.as_fd());
        }
        let opened = self.open_dir(&self.path)?;
        Ok(self.anchor.get_or_init(|| opened).as_fd())
    }

    /// The directory `tail` names below the root, following only a relative
    /// symlink that stays inside the tree.
    ///
    /// A symlink-free `tail` is resolved by
    /// [`fast_io::open_dir_beneath_nofollow`] on the pinned root and held
    /// across consecutive calls for the same `tail`, so a run of files in one
    /// directory resolves it once. A directory swapped for a symlink after it
    /// was resolved keeps resolving to the held inode, as upstream's held
    /// dirfd does. upstream: syscall.c:3770-3788 and `dpc_dir_fd()`
    /// (syscall.c:3812).
    ///
    /// When that walk meets a symlink (`ELOOP` or `ENOTDIR`), `tail` is
    /// resolved again with [`fast_io::open_dir_beneath`], which follows an
    /// in-tree relative symlink and refuses an absolute target, a `..` above
    /// the root and a hop overrun with `ELOOP`. That result is not held: the
    /// slot is shared with the sandbox, whose callers rely on it never holding
    /// a directory reached through a symlink. upstream: syscall.c:2657-2715
    /// `do_utimensat_at()` and the chmod fallback resolve the parent with
    /// `secure_relative_dirfd()`, whose `ds_descend()` (syscall.c:3103-3173)
    /// follows exactly these symlinks.
    #[cfg(unix)]
    pub(crate) fn held_dir_beneath(&self, tail: &Path) -> std::io::Result<Arc<OwnedFd>> {
        use fast_io::errno::{ELOOP, ENOTDIR};

        let anchor = self.anchor()?;
        match self
            .held
            .get_or_open(tail, || fast_io::open_dir_beneath_nofollow(anchor, tail))
        {
            Err(error) if matches!(error.raw_os_error(), Some(ELOOP | ENOTDIR)) => {
                fast_io::open_dir_beneath(anchor, tail).map(Arc::new)
            }
            held => held,
        }
    }

    /// Opens `dir`, the root or a single-file root's parent, the way upstream
    /// enters the destination.
    ///
    /// - Operator-named: the ownership walk, which follows a symlink owned by
    ///   uid 0 or our euid and refuses any other (`ELOOP`). upstream: util1.c
    ///   change_dir() open_no_attacker_symlinks_dirfd().
    /// - Daemon-served: the module root is opened as the operator's, and the
    ///   peer's remainder is walked beneath it on every platform the way
    ///   upstream's `ds_descend()` walks it (syscall.c:3103): a relative
    ///   in-tree symlink is followed, an absolute target or a climb above the
    ///   module is refused (`ELOOP`).
    #[cfg(unix)]
    pub(crate) fn open_dir(&self, dir: &Path) -> std::io::Result<OwnedFd> {
        // upstream: util1.c change_dir() - the receiver entered the destination
        // once with fchdir(); its pinned descriptor is that cwd.
        if let Some(pinned) = fast_io::confinement::pinned_destination_root_for(dir) {
            return pinned.as_fd().try_clone_to_owned();
        }
        let Some(module_root) = &self.module_root else {
            return fast_io::operator_open_dir(dir);
        };
        let tail = dir
            .strip_prefix(module_root)
            .map_err(|_| std::io::Error::from_raw_os_error(fast_io::errno::EXDEV))?;
        fast_io::DirSandbox::open_dest_anchor_confined(
            module_root,
            tail,
            fast_io::dir_sandbox::ConfinePolicy::operator_trusted(),
        )?
        .root_dirfd()
        .try_clone_to_owned()
    }
}

/// Two roots are the same root when the operator named the same path; the
/// pinned descriptor is a cache, not identity.
impl PartialEq for DestinationRoot {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}

impl Eq for DestinationRoot {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The receiver hands its destination sandbox's held-parent cache to the
    /// metadata applier. A nested parent the sandbox already resolved must
    /// reach the applier as the same descriptor, not as a second open: with a
    /// private cache each, every nested parent was opened once per consumer.
    #[test]
    fn a_shared_cache_opens_each_nested_parent_once_for_both_consumers() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("a/b")).expect("tree");
        let sandbox = fast_io::DirSandbox::open_root(temp.path()).expect("sandbox");
        let parent = Path::new("a/b");

        let shared =
            DestinationRoot::new(temp.path().to_path_buf()).sharing_held(sandbox.held_dir());
        let from_sandbox = sandbox.held_parent(parent).expect("sandbox parent");
        let from_root = shared.held_dir_beneath(parent).expect("root parent");
        assert!(
            Arc::ptr_eq(&from_sandbox, &from_root),
            "the applier must reuse the parent the sandbox opened"
        );

        let private = DestinationRoot::new(temp.path().to_path_buf());
        let separate = private.held_dir_beneath(parent).expect("private parent");
        assert!(
            !Arc::ptr_eq(&from_sandbox, &separate),
            "control: an unshared root resolves the parent itself"
        );
    }

    fn inode(fd: &OwnedFd) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::File::from(fd.try_clone().expect("dup"))
            .metadata()
            .expect("fstat")
            .ino()
    }

    fn root_with_link(target: &str) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("dst");
        std::fs::create_dir_all(root.join("real/b")).expect("tree");
        std::fs::create_dir_all(temp.path().join("outside/b")).expect("outside");
        std::os::unix::fs::symlink(target, root.join("a")).expect("symlink");
        (temp, root)
    }

    /// `dst/a -> real` is followed to `real/b`, as upstream's
    /// do_utimensat_at() resolves the parent through secure_relative_dirfd()
    /// (syscall.c:2700, the ds_descend() rule): a relative in-tree symlink is
    /// walked, so times and mode land on the file the operator sees.
    #[test]
    fn a_relative_in_tree_directory_symlink_is_followed() {
        let (_keep, root) = root_with_link("real");
        let dest = DestinationRoot::new(root.clone());
        let held = dest
            .held_dir_beneath(Path::new("a/b"))
            .expect("in-tree link");
        let want = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(root.join("real/b")).expect("stat").ino()
        };
        assert_eq!(inode(&held), want);
    }

    /// An absolute target and a `..` climb above the root are escapes:
    /// ds_descend() refuses both with ELOOP (syscall.c:3165-3168, :3107-3110).
    #[test]
    fn an_escaping_directory_symlink_is_refused() {
        for target in ["../outside", "real/../../outside"] {
            let (_keep, root) = root_with_link(target);
            let err = DestinationRoot::new(root)
                .held_dir_beneath(Path::new("a/b"))
                .expect_err(target);
            assert_eq!(err.raw_os_error(), Some(fast_io::errno::ELOOP), "{target}");
        }
        let (keep, root) = root_with_link("/");
        std::fs::remove_file(root.join("a")).expect("unlink");
        std::os::unix::fs::symlink(keep.path().join("outside"), root.join("a")).expect("abs");
        let err = DestinationRoot::new(root)
            .held_dir_beneath(Path::new("a/b"))
            .expect_err("absolute target");
        assert_eq!(err.raw_os_error(), Some(fast_io::errno::ELOOP));
    }

    /// The receiver's sandbox shares this cache and trusts it never to hold a
    /// directory reached through a symlink (`DirSandbox::held_parent`). A
    /// followed in-tree link must therefore stay out of the shared slot.
    #[test]
    fn a_followed_symlink_never_enters_the_shared_cache() {
        let (_keep, root) = root_with_link("real");
        let sandbox = fast_io::DirSandbox::open_root(&root).expect("sandbox");
        let shared = DestinationRoot::new(root).sharing_held(sandbox.held_dir());
        shared.held_dir_beneath(Path::new("a/b")).expect("followed");
        assert!(sandbox.held_parent(Path::new("a/b")).is_none());
    }

    /// A followed directory is not held, so `a` swapped for an escaping
    /// symlink after one resolve is judged afresh by the next and refused,
    /// never served from a cache; the first descriptor still names `real/b`.
    #[test]
    fn a_swap_after_the_resolve_is_refused_on_the_next_resolve() {
        let (keep, root) = root_with_link("real");
        let dest = DestinationRoot::new(root.clone());
        let first = dest.held_dir_beneath(Path::new("a/b")).expect("followed");
        std::fs::remove_file(root.join("a")).expect("unlink");
        std::os::unix::fs::symlink(keep.path().join("outside"), root.join("a")).expect("swap");
        let err = dest
            .held_dir_beneath(Path::new("a/b"))
            .expect_err("swapped to an absolute target");
        assert_eq!(err.raw_os_error(), Some(fast_io::errno::ELOOP));
        let real = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(root.join("real/b")).expect("stat").ino()
        };
        assert_eq!(inode(&first), real);
    }
}
