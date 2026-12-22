//! The operand directory the sender is in, for removals that name an entry
//! relative to it.
//!
//! Upstream enters an operand's directory with `change_pathname()` and stays
//! there while the entries it handles come from that operand, so a directory
//! replaced meanwhile does not redirect them. Here the directory is held only
//! in a session that removes source files; a source file is opened beneath its
//! own pinned root.
//!
//! # Upstream Reference
//!
//! - `flist.c:660-703` - `change_pathname()`
//! - `flist.c:2929-2937` - an operand is entered before it is scanned
//! - `sender.c:421` - and again before a removal, when another one was entered
//! - `sender.c:579` - and when a request names another operand's entry

use std::ffi::OsString;
use std::io;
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
    /// - `flist.c:673-674` - returns at once for the same `F_PATHNAME`
    /// - `util1.c:1430-1470` - `change_dir()`: `secure_relative_dirfd()` and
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
    /// `/`, the base of an absolute `--relative` name, cannot be replaced and
    /// is not held; `--files-from` entries are resolved from their own held
    /// base.
    fn holds_operand_dir(&self, base: &Path) -> bool {
        self.config.flags.remove_source_files
            && !self.config.flags.dry_run
            && self.files_from_base.is_none()
            && base != Path::new("/")
    }

    /// Whether this session resolves an operand's directory beneath the module
    /// root. The root's descriptor is held only by a session no chroot guards.
    fn guards_operand_dirs(&self) -> bool {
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
    /// - `sender.c:421-422` - `if (!change_pathname(file, NULL, 0)) return;`
    /// - `sender.c:83-204` - `secure_sender_parent_fd()`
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
            // The base of an operand's `.` entry keeps the operand's spelling.
            let dir = engine::local_copy::dot_dir_operand_dir(&base);
            self.report_change_dir_failure(dir.as_deref().unwrap_or(&base), &error);
            return None;
        }
        let opted_out = fast_io::confinement::session_optout_allowed();
        if self.config.connection.served_module_root().is_none() || opted_out {
            if let Some(held) = self.operand_dir.as_ref().filter(|held| held.base == base) {
                return Some(held.dir.parent_of(self.file_list[ndx].path()));
            }
            if opted_out {
                let relative = path.strip_prefix("/").unwrap_or(&path);
                return Some(
                    fast_io::EnteredDir::enter(Path::new("/"))
                        .and_then(|root| root.parent_of(relative)),
                );
            }
        }
        Some(fast_io::owner_trusted_parent_kind(
            &path,
            fast_io::confinement::PathKind::Confined,
        ))
    }
}
