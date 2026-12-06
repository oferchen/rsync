//! The root a daemon session serves its module from, recorded once.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;

/// The module root a daemon session serves, recorded once at session setup.
///
/// It is the single answer to "where is the module": every diagnostic that
/// strips the module root (`full_fname()`), every name built from it (a
/// sanitized merge-file name) and the receiver's confined destination walk
/// read it here, so none of them re-derives the root from the working
/// directory or from the spelling a path happens to carry.
///
/// # Upstream Reference
///
/// - `clientserver.c:901-918` - `module_dir`, the normalized module path,
///   rewritten only by a chroot.
/// - `util1.c:1540-1547` - `full_fname()` strips `module_dirlen` bytes of
///   `curr_dir`, the length of that absolute `module_dir`.
/// - `exclude.c:735-746` `parse_merge_name()` - a relative merge name is
///   joined onto the module-rooted `dirbuf`.
#[derive(Clone, Debug)]
pub struct ServedRoot {
    path: PathBuf,
    canonical: PathBuf,
    from_cwd: bool,
    #[cfg(unix)]
    fd: Option<Arc<std::os::fd::OwnedFd>>,
}

impl ServedRoot {
    /// A session serving the module at `path`, upstream's `module_dir`.
    ///
    /// `from_cwd` says the process working directory is that root and paths
    /// spelled relative are spelled from it. Only a privileged session that
    /// entered the module before its privilege drop is served that way
    /// (`clientserver.c:1063` before the setgid/setuid at `:1102`, `:1127`);
    /// a rootless or chrooted session names the module by `path`.
    #[must_use]
    pub fn new(path: PathBuf, from_cwd: bool) -> Self {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
        Self {
            path,
            canonical,
            from_cwd,
            #[cfg(unix)]
            fd: None,
        }
    }

    /// The root's own descriptor, opened before the privilege drop.
    ///
    /// Present for a session no chroot guards (unchrooted, or the inner path
    /// of a `/./` chroot): the receiver walks the client's
    /// destination beneath it, never beneath the process working directory.
    #[cfg(unix)]
    #[must_use]
    pub fn with_fd(mut self, fd: Arc<std::os::fd::OwnedFd>) -> Self {
        self.fd = Some(fd);
        self
    }

    /// The module root, upstream's `module_dir`.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The module root with every symlink resolved, which the daemon re-roots
    /// a peer's absolute alt-basis, backup and partial directories at.
    #[must_use]
    pub fn canonical(&self) -> &Path {
        &self.canonical
    }

    /// The directory a relative path is spelled from: the module root while
    /// it is the process working directory, otherwise none.
    #[must_use]
    pub fn cwd_anchor(&self) -> Option<&Path> {
        self.from_cwd.then_some(self.path.as_path())
    }

    /// The root's descriptor, when the session holds one.
    #[cfg(unix)]
    #[must_use]
    pub fn fd(&self) -> Option<&Arc<std::os::fd::OwnedFd>> {
        self.fd.as_ref()
    }
}

impl PartialEq for ServedRoot {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(unix)]
        let same_fd = {
            self.fd.as_ref().map(std::os::fd::AsRawFd::as_raw_fd)
                == other.fd.as_ref().map(std::os::fd::AsRawFd::as_raw_fd)
        };
        #[cfg(not(unix))]
        let same_fd = true;
        self.path == other.path
            && self.canonical == other.canonical
            && self.from_cwd == other.from_cwd
            && same_fd
    }
}

impl Eq for ServedRoot {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_session_served_from_its_cwd_anchors_relative_spellings() {
        let root = tempfile::tempdir().expect("root");
        assert_eq!(
            ServedRoot::new(root.path().to_path_buf(), true).cwd_anchor(),
            Some(root.path())
        );
        assert_eq!(
            ServedRoot::new(root.path().to_path_buf(), false).cwd_anchor(),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_canonical_root_resolves_a_symlinked_path_and_keeps_the_spelled_one() {
        let base = tempfile::tempdir().expect("base");
        let real = base.path().join("real");
        std::fs::create_dir(&real).expect("mkdir real");
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let served = ServedRoot::new(link.clone(), false);
        assert_eq!(served.path(), link);
        assert_eq!(served.canonical(), real.canonicalize().expect("canonical"));
    }
}
