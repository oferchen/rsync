//! Explicit source roots a non-daemon sender holds by identity.
//!
//! Upstream pins every operator-named source directory when the file list is
//! built and reads file content beneath it, so a directory component swapped
//! for a symlink between the scan and the read cannot redirect the read out of
//! the tree, and a root replaced wholesale is refused with `ELOOP`.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/flist.c:235-307` `remember_sender_source_root()` /
//!   `remember_sender_source_arg()` - which roots are recorded
//! - `rsync-3.5.2/flist.c:309-339` `sender_source_root_fd_for()` - one held
//!   root at a time, refused with `ELOOP` on a dev/ino change
//! - `rsync-3.5.2/flist.c:346-388` `open_sender_source_path()` - the longest
//!   matching root, then `secure_relative_open_at()` beneath it
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// One recorded root: its cleaned absolute path and the identity it had when
/// the file list was built.
#[derive(Debug)]
struct SourceRoot {
    path: PathBuf,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

#[derive(Debug, Default)]
struct Inner {
    roots: Vec<SourceRoot>,
    #[cfg(unix)]
    held: Option<(usize, Arc<File>)>,
}

/// The explicit source roots of one transfer.
///
/// Built while the file list is scanned and consulted for every content open.
/// Only one root is held open at a time, so a long operand list cannot exhaust
/// the descriptor limit (`flist.c:308-309`).
#[derive(Debug, Default)]
pub struct SourceRoots {
    inner: Mutex<Inner>,
}

/// The validated root a source path resolves beneath.
#[derive(Debug)]
pub struct HeldRoot {
    /// The root directory, checked against its recorded identity.
    pub anchor: Arc<File>,
    /// The root's cleaned absolute path.
    pub root: PathBuf,
    /// The source path relative to [`root`](Self::root).
    pub relative: PathBuf,
}

impl SourceRoots {
    /// An empty set; every [`open`](Self::open) reports no match.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the root an operand contributes.
    ///
    /// A directory operand is its own root. Any other operand pins its
    /// parent directory, re-stated (following symlinks) so the identity is the
    /// directory the operator named. A parent that is not a directory, or that
    /// cannot be stated, records nothing.
    ///
    /// # Errors
    ///
    /// Fails only when the current directory cannot be read to make a relative
    /// operand absolute.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/flist.c:285-307` `remember_sender_source_arg()`
    pub fn remember_operand(
        &self,
        path: &Path,
        is_dir: bool,
        dev: u64,
        ino: u64,
    ) -> io::Result<()> {
        let full = full_path(path)?;
        if is_dir {
            self.remember_root(full, dev, ino);
            return Ok(());
        }
        let Some(parent) = full.parent() else {
            return Ok(());
        };
        if let Some((dev, ino)) = directory_identity(parent) {
            self.remember_root(parent.to_path_buf(), dev, ino);
        }
        Ok(())
    }

    /// upstream: `flist.c:263-283` `remember_sender_source_root()` - the first
    /// identity recorded for a path wins.
    fn remember_root(&self, path: PathBuf, dev: u64, ino: u64) {
        let mut inner = self.lock();
        if inner.roots.iter().any(|root| root.path == path) {
            return;
        }
        #[cfg(not(unix))]
        let _ = (dev, ino);
        inner.roots.push(SourceRoot {
            path,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        });
    }

    /// The validated root `path` lies beneath: the longest recorded root
    /// containing it.
    ///
    /// `None` means no root contains `path`. `Some(Err(ELOOP))` reports a
    /// root whose identity changed since it was recorded.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/flist.c:346-376` `open_sender_source_path()`'s root
    ///   match and `sender_source_root_fd_for()`
    #[must_use]
    pub fn held_root(&self, path: &Path) -> Option<io::Result<HeldRoot>> {
        let full = match full_path(path) {
            Ok(full) => full,
            Err(error) => return Some(Err(error)),
        };
        let mut inner = self.lock();
        let (index, root, relative) = inner
            .roots
            .iter()
            .enumerate()
            .filter_map(|(index, root)| Some((index, &root.path, beneath(&full, &root.path)?)))
            .max_by_key(|(_, root, _)| root.as_os_str().len())?;
        let root = root.clone();
        let relative = relative.to_path_buf();
        Some(anchor(&mut inner, index).map(|anchor| HeldRoot {
            anchor,
            root,
            relative,
        }))
    }

    /// Opens `path` for reading beneath the longest recorded root containing
    /// it, with the leaf `O_NOFOLLOW`.
    ///
    /// `None` means no root contains `path`, and the caller keeps its own
    /// open. A root whose identity changed is refused with `ELOOP`; a parent
    /// swapped for a symlink that leaves the root is refused by the walk
    /// beneath it.
    ///
    /// Non-Unix targets have no `*at` resolver and report no match.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/flist.c:377-380` `secure_relative_open_at(rootfd, rel, ...)`
    #[must_use]
    pub fn open(&self, path: &Path, noatime: bool) -> Option<io::Result<File>> {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            let held = self.held_root(path)?;
            Some(held.and_then(|held| {
                crate::confined_open::open_source_beneath(
                    held.anchor.as_fd(),
                    &held.relative,
                    noatime,
                )
            }))
        }
        #[cfg(not(unix))]
        {
            let _ = (path, noatime);
            None
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The held descriptor for root `index`, reopened and re-checked when a
/// different root was held.
///
/// upstream: `flist.c:312-339` `sender_source_root_fd_for()`
#[cfg(unix)]
fn anchor(inner: &mut Inner, index: usize) -> io::Result<Arc<File>> {
    use std::os::unix::fs::MetadataExt;
    if let Some((owner, fd)) = inner.held.as_ref()
        && *owner == index
    {
        return Ok(Arc::clone(fd));
    }
    inner.held = None;
    let root = &inner.roots[index];
    let dir = File::from(crate::secure_dir::open_trusted_dir(&root.path)?);
    let meta = dir.metadata()?;
    if meta.dev() != root.dev || meta.ino() != root.ino {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    let dir = Arc::new(dir);
    inner.held = Some((index, Arc::clone(&dir)));
    Ok(dir)
}

#[cfg(not(unix))]
fn anchor(_inner: &mut Inner, _index: usize) -> io::Result<Arc<File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "held source roots are Unix-only",
    ))
}

/// The identity of `path` when it names a directory, following symlinks.
///
/// upstream: `flist.c:303-306` - `do_stat(full, &parent_st) == 0 &&
/// S_ISDIR(parent_st.st_mode)`
#[cfg(unix)]
fn directory_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn directory_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// `path` made absolute against the current directory with `.` dropped and
/// `..` collapsed lexically, so a root and the file paths beneath it compare
/// component-wise.
///
/// upstream: `flist.c:244-258` `sender_source_full_path()` - `pathjoin(curr_dir,
/// path)` then `clean_fname(CFN_COLLAPSE_DOT_DOT_DIRS | CFN_DROP_TRAILING_DOT_DIR)`
///
/// # Errors
///
/// Fails when the current directory cannot be read to make `path` absolute.
pub fn full_path(path: &Path) -> io::Result<PathBuf> {
    if is_clean_absolute(path) {
        return Ok(path.to_path_buf());
    }
    let absolute = std::path::absolute(path)?;
    let mut full = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                full.pop();
            }
            other => full.push(other),
        }
    }
    Ok(full)
}

/// Whether `path` is already what [`full_path`] makes of it: absolute, with
/// no empty, `.` or `..` component and no trailing separator. A sender that
/// reads every entry beneath one root then skips rebuilding it.
#[cfg(unix)]
fn is_clean_absolute(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(rest) = path.as_os_str().as_bytes().strip_prefix(b"/") else {
        return false;
    };
    rest.is_empty()
        || rest
            .split(|&byte| byte == b'/')
            .all(|component| !matches!(component, b"" | b"." | b".."))
}

#[cfg(not(unix))]
fn is_clean_absolute(_path: &Path) -> bool {
    false
}

/// `full` relative to `root` when `root` contains it, both as [`full_path`]
/// returns them. Clean paths compare by bytes: `root` must be followed by a
/// separator or the end, so `/src` never contains `/src2`.
#[cfg(unix)]
fn beneath<'a>(full: &'a Path, root: &Path) -> Option<&'a Path> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let root = root.as_os_str().as_bytes();
    let rest = full.as_os_str().as_bytes().strip_prefix(root)?;
    let rest = if rest.is_empty() || root.ends_with(b"/") {
        rest
    } else {
        rest.strip_prefix(b"/")?
    };
    Some(Path::new(OsStr::from_bytes(rest)))
}

#[cfg(not(unix))]
fn beneath<'a>(full: &'a Path, root: &Path) -> Option<&'a Path> {
    full.strip_prefix(root).ok()
}

#[cfg(all(test, unix))]
mod tests;
