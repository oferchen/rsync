//! The operand directory the sender is in, for removals and xattr reads that
//! name an entry relative to it.
//!
//! Upstream enters an operand's directory with `change_pathname()` and stays
//! there while the entries it handles come from that operand, so a directory
//! replaced meanwhile does not redirect them. Here the directory is held only
//! in a session that removes source files or re-reads xattrs; a source file is
//! opened beneath its own pinned root.
//!
//! # Upstream Reference
//!
//! - `flist.c:681-724` - `change_pathname()`
//! - `flist.c:3006-3014` - an operand is entered before it is scanned
//! - `sender.c:427` - and again before a removal, when another one was entered
//! - `sender.c:628` - and when a request names another operand's entry

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;

use super::GeneratorContext;

/// One entered operand directory: upstream's `pathname` and the working
/// directory that goes with it.
#[derive(Debug)]
pub(crate) struct OperandDir {
    base: Arc<Path>,
    dir: fast_io::EnteredDir,
}

impl GeneratorContext {
    /// Enters `base`, the directory of an operand, unless it is the one held.
    ///
    /// A daemon whose module no chroot guards (unchrooted, or the inner path
    /// of a `/./` chroot) resolves it beneath the module root and refuses one
    /// that leaves it; every other sender follows the path as it stands. On an
    /// error no directory is held, as upstream clears `pathname`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:690-691` - returns at once for the same `F_PATHNAME`
    /// - `util1.c:1552-1592` - `change_dir()`: `secure_relative_dirfd()` and
    ///   `fchdir()` for a daemon without the `insecure links` opt-out,
    ///   `chdir()` otherwise
    pub(in crate::generator) fn enter_operand_dir(&mut self, base: &Arc<Path>) -> io::Result<()> {
        if !self.holds_operand_dir(base)
            || self
                .operand_dir
                .as_ref()
                .is_some_and(|held| Arc::ptr_eq(&held.base, base) || held.base == *base)
        {
            return Ok(());
        }
        self.operand_dir = None;
        let dir = if self.guards_operand_dirs() {
            self.source_open().enter_operand_dir(base)?
        } else {
            fast_io::EnteredDir::enter(base)?
        };
        self.operand_dir = Some(OperandDir {
            base: Arc::clone(base),
            dir,
        });
        Ok(())
    }

    /// Whether this session acts relative to the operand directory `base`.
    ///
    /// `/`, the base of an absolute `--relative` name, cannot be replaced. It
    /// lies above every `--confine-root`, so entering it would be refused.
    fn holds_operand_dir(&self, base: &Path) -> bool {
        (cfg!(feature = "xattr") && self.config.flags.xattrs && base != Path::new("/"))
            || self.removes_beneath(base)
    }

    /// Whether source files are removed relative to the held `base`.
    ///
    /// `/`, the base of an absolute `--relative` name, cannot be replaced;
    /// `--files-from` entries are resolved from their own held base.
    fn removes_beneath(&self, base: &Path) -> bool {
        self.config.flags.remove_source_files
            && !self.config.flags.dry_run
            && self.files_from_base.is_none()
            && base != Path::new("/")
    }

    /// Enters the directory of entry `ndx`'s operand before its request is
    /// answered. `false` means it could not be entered: the failure is
    /// reported, and the caller reads the rest of the request and declines the
    /// item without reading anything from the source.
    ///
    /// Upstream drops the item with its request unread, so the next read takes
    /// request bytes for an index and the run ends there, with the later files
    /// missing. Here only this item is lost.
    ///
    /// Without `-X` a failure is left to the open of the file, which reports
    /// it, and to the removal, which enters the directory again.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:628` - `if (!change_pathname(file, NULL, 0)) continue;`
    /// - `flist.c:711-720` - the `change_dir %s failed` line and
    ///   `IOERR_GENERAL`
    pub(in crate::generator) fn enter_entry_operand<W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
        ndx: usize,
    ) -> io::Result<bool> {
        let base = Arc::clone(&self.source_bases[ndx]);
        let Err(error) = self.enter_operand_dir(&base) else {
            return Ok(true);
        };
        if !self.config.flags.xattrs {
            return Ok(true);
        }
        self.report_operand_dir_failure(&base, &error);
        self.flush_flist_diagnostics(writer)?;
        Ok(false)
    }

    /// Queues the `change_dir` line for an operand directory that could not
    /// be entered again.
    fn report_operand_dir_failure(&mut self, base: &Path, error: &io::Error) {
        // The base of an operand's `.` entry keeps the operand's spelling.
        let dir = engine::local_copy::dot_dir_operand_dir(base);
        self.report_change_dir_failure(dir.as_deref().unwrap_or(base), error, None);
    }

    /// Under `--confine-root`, finds the directory of entry `ndx` before its
    /// requested values are read and keeps it in `request`, so that no value
    /// comes from outside the root. `false` means the directory now leads out
    /// of the root, or is gone: that is reported, and the caller declines the
    /// item.
    ///
    /// A directory that leads elsewhere inside the root is followed, as
    /// `get_xattr_data()` does by reading the path (xattrs.c:200-203). An open
    /// of the file itself stays beneath the operand (sender.c:768-782).
    #[cfg(feature = "xattr")]
    pub(in crate::generator) fn confine_xattr_request<W: Write>(
        &mut self,
        writer: &mut super::super::writer::ServerWriter<W>,
        ndx: usize,
        request: Option<&mut super::protocol_io::XattrRequest>,
    ) -> io::Result<bool> {
        let Some(request) = request.filter(|request| request.asks_for_values()) else {
            return Ok(true);
        };
        // The directory of a `.` entry is the operand itself, judged when it
        // was entered.
        if fast_io::confinement::session_local_confine_root().is_none()
            || self.file_list[ndx].path().file_name().is_none()
        {
            return Ok(true);
        }
        let path = self.reconstruct_source_path(ndx);
        match self.confined_parent(ndx, &path) {
            Ok(parent) => {
                request.read_beneath(parent);
                Ok(true)
            }
            Err(error) => {
                self.report_change_dir_failure(path.parent().unwrap_or(&path), &error, None);
                self.flush_flist_diagnostics(writer)?;
                Ok(false)
            }
        }
    }

    /// The directory and leaf name of entry `ndx` at `path`, inside the
    /// confinement root.
    #[cfg(feature = "xattr")]
    fn confined_parent(&self, ndx: usize, path: &Path) -> io::Result<(OwnedFd, OsString)> {
        if let Some(base) = &self.files_from_base {
            return base.parent_of(path);
        }
        if let Some(held) = self
            .operand_dir
            .as_ref()
            .filter(|held| held.base == self.source_bases[ndx])
        {
            return held.dir.parent_in_root(self.file_list[ndx].path());
        }
        fast_io::owner_trusted_parent_kind(path, fast_io::confinement::PathKind::Confined)
    }

    /// A path naming entry `ndx` beneath its entered operand directory, or
    /// `None` where the platform cannot spell one (no `/proc`, or a Unix
    /// other than Linux).
    #[cfg(feature = "xattr")]
    pub(in crate::generator) fn path_in_operand_dir(
        &self,
        ndx: usize,
    ) -> Option<std::path::PathBuf> {
        self.operand_dir
            .as_ref()
            .filter(|held| held.base == self.source_bases[ndx])
            .and_then(|held| held.dir.path_of(self.file_list[ndx].path()))
    }

    /// Whether this session resolves an operand's directory beneath the module
    /// root. The root's descriptor is held only by a session no chroot guards.
    pub(in crate::generator) fn guards_operand_dirs(&self) -> bool {
        let connection = &self.config.connection;
        connection.served_module_root().is_some()
            && connection
                .served_root
                .as_ref()
                .is_some_and(|root| root.fd().is_some())
    }

    /// The directory and leaf name to remove entry `ndx` by, or `None` when
    /// its operand could not be entered; that failure is queued for
    /// `flush_flist_diagnostics` and nothing is removed.
    ///
    /// A daemon enters the operand like any other sender, then resolves the
    /// entry's full path beneath the module root.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:427-428` - `if (!change_pathname(file, NULL, 0)) return;`
    /// - `sender.c:86-207` - `secure_sender_parent_fd()`
    pub(in crate::generator) fn source_removal_parent(
        &mut self,
        ndx: usize,
    ) -> Option<io::Result<(OwnedFd, OsString)>> {
        let path = self.reconstruct_source_path(ndx);
        if let Some(base) = &self.files_from_base {
            return Some(base.parent_of(&path));
        }
        let base = Arc::clone(&self.source_bases[ndx]);
        if let Err(error) = self.enter_operand_dir(&base) {
            self.report_operand_dir_failure(&base, &error);
            return None;
        }
        let opted_out = fast_io::confinement::session_optout_allowed();
        if self.config.connection.served_module_root().is_none() || opted_out {
            let removes_beneath = self.removes_beneath(&base);
            if let Some(held) = self
                .operand_dir
                .as_ref()
                .filter(|held| removes_beneath && held.base == base)
            {
                return Some(held.dir.parent_of(self.file_list[ndx].path()));
            }
            if opted_out {
                let relative = path.strip_prefix("/").unwrap_or(&path);
                return Some(
                    fast_io::EnteredDir::enter(Path::new("/"))
                        .and_then(|root| root.parent_of(relative)),
                );
            }
            // `/` is entered here, as it is not held. An absolute `--relative`
            // name is resolved in one walk (upstream: sender.c:127-146), one
            // behind a leading `/./` like any other operand's. Under a
            // confinement root the walk below judges both instead. A daemon is not
            // here: it always has a module root, also for a module at `/`.
            if *base == *Path::new("/") && self.confine_root().is_none() {
                let entry = &self.file_list[ndx];
                return Some(if entry.is_rooted() {
                    fast_io::absolute_source_parent(&path)
                } else {
                    fast_io::EnteredDir::enter(&base).and_then(|dir| dir.parent_of(entry.path()))
                });
            }
        }
        Some(fast_io::owner_trusted_parent_kind(
            &path,
            fast_io::confinement::PathKind::Confined,
        ))
    }
}
