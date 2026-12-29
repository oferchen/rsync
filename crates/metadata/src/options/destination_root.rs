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
    /// No path lies beneath this root, see [`Self::with_nothing_beneath`].
    #[cfg(unix)]
    nothing_beneath: bool,
    /// The daemon module that `path` lies beneath, when a daemon serves it.
    #[cfg(unix)]
    module_root: Option<PathBuf>,
    #[cfg(unix)]
    anchor: OnceLock<OwnedFd>,
    /// The directory below the root the current run of entries lives in,
    /// held so consecutive applies in it do not re-resolve it.
    #[cfg(unix)]
    held: Arc<fast_io::HeldDir>,
    /// The same, for a directory reached through an in-tree symlink. Kept
    /// apart from `held`, which the receiver's sandbox shares and trusts never
    /// to hold such a directory.
    #[cfg(unix)]
    followed: fast_io::HeldDir,
}

impl DestinationRoot {
    /// Records `path` as the operator's destination root; nothing is opened yet.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            #[cfg(unix)]
            nothing_beneath: false,
            #[cfg(unix)]
            module_root: None,
            #[cfg(unix)]
            anchor: OnceLock::new(),
            #[cfg(unix)]
            held: Arc::new(fast_io::HeldDir::new()),
            #[cfg(unix)]
            followed: fast_io::HeldDir::new(),
        }
    }

    /// The root for an entry of the backup area: its path is resolved as a whole
    /// by the ownership walk, like any path outside the destination.
    #[cfg(unix)]
    pub(crate) fn with_nothing_beneath() -> Self {
        Self {
            nothing_beneath: true,
            ..Self::new(PathBuf::new())
        }
    }

    /// The part of `path` below the root, or `None` for a path outside it.
    #[cfg(unix)]
    pub(crate) fn tail_of<'p>(&self, path: &'p Path) -> Option<&'p Path> {
        if self.nothing_beneath {
            return None;
        }
        path.strip_prefix(&self.path).ok()
    }

    /// Whether `path` is the root itself.
    #[cfg(unix)]
    pub(crate) fn is_entry(&self, path: &Path) -> bool {
        self.tail_of(path) == Some(Path::new(""))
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
    /// upstream: `syscall.c:4416-4433` `held_dfd_for()` - one held parent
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
    /// dirfd does. upstream: syscall.c:4189-4207 and `dpc_dir_fd()`
    /// (syscall.c:4238).
    ///
    /// When that walk may have met a symlink
    /// ([`fast_io::nofollow_open_may_be_symlink`]), `tail` is resolved again with
    /// [`fast_io::open_dir_beneath`], which follows an in-tree relative
    /// symlink and refuses an absolute target, a `..` above the root and a hop
    /// overrun with `ELOOP`. That directory is held too, in a slot of its own
    /// (the shared one is the sandbox's, whose callers rely on it never
    /// holding a directory reached through a symlink), so a run of files below
    /// the link walks it once and a link re-pointed after the walk keeps
    /// resolving to the held inode. Resolving any other `tail` without a
    /// symlink releases it, as upstream's cache drops a divergent tail.
    ///
    /// upstream: rsync.c:556 `set_file_attrs()` takes the entry's parent from
    /// `held_dfd_for()` (syscall.c:4416); `dpc_dir_fd()` (syscall.c:4238-4324)
    /// resolves each new component with `ds_descend()`, which treats a
    /// `NOFOLLOW_HIT_SYMLINK()` errno and `ENOTDIR` alike as a possible
    /// symlink (syscall.c:3538), follows an
    /// in-tree one (syscall.c:3576) and holds the directory it reached
    /// (syscall.c:4310-4317).
    #[cfg(unix)]
    pub(crate) fn held_dir_beneath(&self, tail: &Path) -> std::io::Result<Arc<OwnedFd>> {
        if let Some(followed) = self.followed.get(tail) {
            return Ok(followed);
        }
        let anchor = self.anchor()?;
        match self
            .held
            .get_or_open(tail, || fast_io::open_dir_beneath_nofollow(anchor, tail))
        {
            Err(error) if fast_io::nofollow_open_may_be_symlink(&error) => self
                .followed
                .get_or_open(tail, || fast_io::open_dir_beneath(anchor, tail)),
            held => {
                self.followed.invalidate();
                held
            }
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
    ///   upstream's `ds_descend()` walks it (syscall.c:3506): a relative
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
        #[cfg(unix)]
        if self.nothing_beneath != other.nothing_beneath {
            return false;
        }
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
    /// set_file_attrs() takes the parent from held_dfd_for() (rsync.c:556,
    /// syscall.c:4416), whose ds_descend() walks a relative in-tree symlink
    /// (syscall.c:3576): times and mode land on the file the operator sees.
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
    /// ds_descend() refuses both with ELOOP (syscall.c:3568-3571, :3510-3513).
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

    /// A run of files below a followed link walks it once: upstream's
    /// dpc_dir_fd() reuses the held directory for an unchanged tail
    /// (syscall.c:4289) instead of walking the link again per file.
    #[test]
    fn a_followed_directory_is_held_across_a_run() {
        let (_keep, root) = root_with_link("real");
        let dest = DestinationRoot::new(root);
        let first = dest.held_dir_beneath(Path::new("a/b")).expect("first");
        let again = dest.held_dir_beneath(Path::new("a/b")).expect("again");
        assert!(Arc::ptr_eq(&first, &again), "the run must reuse the walk");
    }

    /// `a` re-pointed outside the tree after the walk: upstream keeps using
    /// the held directory (syscall.c:4310-4317), so the next file of the run still
    /// lands in `real/b` and nothing outside is touched. Once a symlink-free
    /// tail has been resolved the slot is released, and the escaping link is
    /// judged afresh and refused with ELOOP.
    #[test]
    fn a_swap_after_the_walk_keeps_the_held_directory_until_the_tail_changes() {
        let (keep, root) = root_with_link("real");
        let dest = DestinationRoot::new(root.clone());
        let first = dest.held_dir_beneath(Path::new("a/b")).expect("followed");
        std::fs::remove_file(root.join("a")).expect("unlink");
        std::os::unix::fs::symlink(keep.path().join("outside"), root.join("a")).expect("swap");

        let held = dest.held_dir_beneath(Path::new("a/b")).expect("held");
        assert!(Arc::ptr_eq(&first, &held), "the held inode survives a swap");
        let real = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(root.join("real/b")).expect("stat").ino()
        };
        assert_eq!(inode(&held), real);

        dest.held_dir_beneath(Path::new("real/b"))
            .expect("plain tail");
        let err = dest
            .held_dir_beneath(Path::new("a/b"))
            .expect_err("swapped to an absolute target");
        assert_eq!(err.raw_os_error(), Some(fast_io::errno::ELOOP));
    }

    /// `a` replaced by a real directory after the walk: upstream reuses the
    /// held directory for an unchanged tail by name, with no syscall
    /// (syscall.c:4289), so the run keeps writing to `real/b` rather than
    /// re-resolving to the new `a/b`.
    #[test]
    fn a_link_replaced_by_a_directory_keeps_the_held_directory() {
        let (_keep, root) = root_with_link("real");
        let dest = DestinationRoot::new(root.clone());
        let first = dest.held_dir_beneath(Path::new("a/b")).expect("followed");
        std::fs::remove_file(root.join("a")).expect("unlink");
        std::fs::create_dir_all(root.join("a/b")).expect("directory");
        let held = dest.held_dir_beneath(Path::new("a/b")).expect("held");
        assert!(
            Arc::ptr_eq(&first, &held),
            "the held directory serves the run"
        );
    }
}
