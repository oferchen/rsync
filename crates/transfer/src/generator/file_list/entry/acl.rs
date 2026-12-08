//! The sender's ACL read for one file-list entry, and the marker error that
//! drops the entry when the read fails where upstream's does.
#[cfg(all(feature = "acl", target_os = "linux"))]
pub(in crate::generator) use self::read::implied_acls;
use crate::generator::GeneratorContext;
use protocol::acl::RsyncAcl;
#[cfg(all(feature = "acl", target_os = "linux"))]
use std::collections::HashMap;
use std::io;
use std::rc::Rc;
/// An entry's access ACL and, for a directory, its default ACL.
type SenderAcls = (RsyncAcl, Option<RsyncAcl>);
/// The distinct ACL pairs the sender read, each held once; an entry keeps
/// only its slot. Upstream likewise holds one copy per distinct ACL for the
/// whole run, in the lists `find_matching_rsync_acl()` searches.
///
/// upstream: acls.c:452-474 find_matching_rsync_acl(), :888-904
/// send_rsync_acl().
#[derive(Debug, Default)]
pub(in crate::generator) struct SenderAclTable {
    slots: Vec<Rc<SenderAcls>>,
    #[cfg(all(feature = "acl", target_os = "linux"))]
    index: HashMap<Rc<SenderAcls>, u32>,
}
impl SenderAclTable {
    /// Returns the slot holding `acls`, adding them when they are new.
    ///
    /// # Errors
    ///
    /// Fails when the table already holds `u32::MAX` distinct pairs.
    #[cfg(all(feature = "acl", target_os = "linux"))]
    pub(in crate::generator) fn intern(&mut self, acls: SenderAcls) -> io::Result<u32> {
        if let Some(&slot) = self.index.get(&acls) {
            return Ok(slot);
        }
        let slot = u32::try_from(self.slots.len())
            .map_err(|_| io::Error::other("too many distinct ACLs"))?;
        let acls = Rc::new(acls);
        self.index.insert(Rc::clone(&acls), slot);
        self.slots.push(acls);
        Ok(slot)
    }
    /// The ACL pair in `slot`.
    pub(in crate::generator) fn get(&self, slot: u32) -> Option<&SenderAcls> {
        self.slots.get(slot as usize).map(Rc::as_ref)
    }
}
#[cfg(all(feature = "acl", target_os = "linux"))]
mod read {
    use crate::generator::GeneratorContext;
    use protocol::acl::RsyncAcl;
    use protocol::flist::FileEntry;
    use std::fmt;
    use std::io;
    use std::path::{Path, PathBuf};
    /// An entry left out of the file list because its ACL could not be read.
    ///
    /// `failure` is the ACL type and errno text upstream's `get_acl()` names,
    /// or `None` for the silent failure of a corrupt `--fake-super` stash.
    ///
    /// upstream: flist.c:2053-2056 send_file_name().
    #[derive(Debug)]
    pub(in crate::generator) struct AclDrop {
        pub(in crate::generator) name: PathBuf,
        pub(in crate::generator) failure: Option<(&'static str, String)>,
    }
    impl AclDrop {
        /// The line upstream prints for the drop, if any. `dot_child` names an
        /// entry listed from a `.` directory, which upstream's `send_directory()`
        /// spells `./name`.
        ///
        /// upstream: acls.c:752-755 get_rsync_acl().
        pub(in crate::generator) fn message(&self, dot_child: bool) -> Option<String> {
            let (acl_type, error) = self.failure.as_ref()?;
            let dot = if dot_child { "./" } else { "" };
            Some(format!(
                "rsync: [sender] get_acl: sys_acl_get_file({dot}{}, {acl_type}): {error}\n",
                self.name.display(),
            ))
        }
    }
    impl fmt::Display for AclDrop {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "get_acl failed for {}", self.name.display())
        }
    }
    impl std::error::Error for AclDrop {}
    /// The ACLs an entry carries when nothing beyond its mode was read: the
    /// mode-derived access ACL and an empty default ACL, or the empty ACLs of
    /// a `--fake-super` source without a stash.
    ///
    /// upstream: acls.c:604-605 (no stash) and acls.c:748-751
    /// rsync_acl_fake_perms() (no ACL support).
    pub(in crate::generator) fn implied_acls(
        mode: u32,
        is_dir: bool,
        fake_super: bool,
    ) -> (RsyncAcl, Option<RsyncAcl>) {
        let access = if fake_super {
            RsyncAcl::new()
        } else {
            RsyncAcl::from_mode(mode)
        };
        (access, is_dir.then(RsyncAcl::new))
    }
    impl GeneratorContext {
        /// Reads `entry`'s ACLs as upstream's `get_acl()` does while listing
        /// it, keeping them on the entry when they differ from
        /// [`implied_acls`].
        ///
        /// # Errors
        ///
        /// Returns an [`AclDrop`] when upstream fails the read: an error
        /// `no_acl_syscall_error()` does not classify, or a corrupt
        /// `--fake-super` stash. Any other `--fake-super` stash read error
        /// keeps the empty ACL, as `get_xattr_acl()` returning NULL does.
        ///
        /// upstream: acls.c:586-759 get_rsync_acl(), flist.c:2050-2056.
        pub(in crate::generator) fn read_entry_acls(
            &self,
            full_path: &Path,
            entry: &mut FileEntry,
        ) -> io::Result<()> {
            let fake_super = self.config.fake_super;
            let (mode, is_dir) = (entry.mode(), entry.is_dir());
            let drop = |failure| {
                io::Error::other(AclDrop {
                    name: entry.path().clone(),
                    failure,
                })
            };
            let acls = if fake_super {
                // upstream: acls.c:601-631 - only a corrupt stash fails.
                let read =
                    |is_default| match metadata::read_sender_acl(full_path, mode, is_default, true)
                    {
                        Ok(acl) => Ok(acl),
                        Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(drop(None)),
                        Err(_) => Ok(RsyncAcl::new()),
                    };
                (read(false)?, if is_dir { Some(read(true)?) } else { None })
            } else {
                match metadata::LocalAcls::read(full_path, mode, is_dir, false) {
                    Ok(acls) => (acls.access().clone(), acls.default_acl().cloned()),
                    Err(error) => {
                        return Err(drop(Some((
                            error.acl_type(),
                            engine::local_copy::upstream_io_error(&error.error),
                        ))));
                    }
                }
            };
            if acls != implied_acls(mode, is_dir, fake_super) {
                let slot = self.sender_acl_table.borrow_mut().intern(acls)?;
                entry.set_sender_acl_slot(slot);
            }
            Ok(())
        }
    }
}
impl GeneratorContext {
    /// Reports a `create_entry()` failure that dropped the entry for its
    /// ACL, as upstream's `send_file_name()` does, and returns whether it was
    /// one. `dot_child` is [`AclDrop::message`]'s.
    ///
    /// upstream: flist.c:2053-2056 - `io_error |= IOERR_GENERAL` after
    /// get_acl()'s message.
    #[cfg(all(feature = "acl", target_os = "linux"))]
    pub(in crate::generator) fn report_acl_drop(
        &mut self,
        error: &io::Error,
        dot_child: bool,
    ) -> bool {
        let Some(drop) = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<read::AclDrop>())
        else {
            return false;
        };
        if let Some(text) = drop.message(dot_child) {
            self.queue_flist_diagnostic(
                crate::generator::protocol_io::SenderDiagnostic::ErrorXfer,
                text,
            );
        }
        self.add_io_error(crate::generator::io_error_flags::IOERR_GENERAL);
        true
    }
    /// Without ACL support no entry is dropped for its ACL.
    #[cfg(not(all(feature = "acl", target_os = "linux")))]
    #[allow(clippy::unused_self)] // REASON: same signature as the ACL arm
    pub(in crate::generator) const fn report_acl_drop(&mut self, _: &io::Error, _: bool) -> bool {
        false
    }
}
#[cfg(all(test, feature = "acl", target_os = "linux"))]
mod tests {
    //! WHY this matters: upstream's sender leaves an entry out of the file
    //! list, names the failed `sys_acl_get_file()` and sets IOERR_GENERAL when
    //! it cannot read the entry's ACL. Sending a mode-derived ACL instead
    //! makes the receiver strip a real ACL it was never told about, and the
    //! run ends 0 where upstream ends 23 and skips deletions.
    use super::read::AclDrop;
    use crate::config::ServerConfig;
    use crate::generator::GeneratorContext;
    use crate::generator::io_error_flags::IOERR_GENERAL;
    use crate::handshake::HandshakeResult;
    use crate::role::ServerRole;
    use protocol::ProtocolVersion;
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    fn generator(fake_super: bool) -> GeneratorContext {
        let handshake = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let mut config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: vec![OsString::from(".")],
            ..Default::default()
        };
        config.flags.acls = true;
        config.flags.numeric_ids = crate::NumericIds::Explicit;
        config.fake_super = fake_super;
        GeneratorContext::new_for_test(&handshake, config)
    }

    fn file(dir: &Path, name: &str, mode: u32) -> (PathBuf, fast_io::EntryMetadata) {
        let path = dir.join(name);
        std::fs::write(&path, b"data").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let meta = fast_io::EntryMetadata::from(std::fs::symlink_metadata(&path).unwrap());
        (path, meta)
    }

    fn create(
        ctx: &GeneratorContext,
        path: &Path,
        name: &str,
        meta: &fast_io::EntryMetadata,
    ) -> std::io::Result<protocol::flist::FileEntry> {
        ctx.create_entry(path, PathBuf::from(name), meta, 2)
    }

    /// A read error `no_acl_syscall_error()` does not classify (here ENOENT
    /// from a file that vanished after its stat) drops the entry with
    /// upstream's exact line and IOERR_GENERAL.
    #[test]
    fn unreadable_acl_drops_the_entry_with_upstreams_line() {
        let dir = TempDir::new().unwrap();
        let (path, meta) = file(dir.path(), "f", 0o644);
        std::fs::remove_file(&path).unwrap();
        let mut ctx = generator(false);
        let error = create(&ctx, &path, "f", &meta).unwrap_err();
        assert!(ctx.report_acl_drop(&error, true));
        let lines: Vec<&str> = ctx
            .pending_flist_diagnostics
            .iter()
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            lines,
            [
                "rsync: [sender] get_acl: sys_acl_get_file(./f, ACL_TYPE_ACCESS): No such file or directory (2)\n"
            ]
        );
        assert_eq!(ctx.io_error() & IOERR_GENERAL, IOERR_GENERAL);
    }

    /// A corrupt `--fake-super` stash fails upstream's `get_acl()` without a
    /// message (acls.c:606-609); the entry is still dropped.
    #[test]
    fn corrupt_fake_super_stash_drops_the_entry_silently() {
        let dir = TempDir::new().unwrap();
        let (path, meta) = file(dir.path(), "f", 0o644);
        if xattr::set(&path, "user.rsync.%aacl", b"short").is_err() {
            eprintln!("skipping: user xattrs unsupported here");
            return;
        }
        let mut ctx = generator(true);
        let error = create(&ctx, &path, "f", &meta).unwrap_err();
        assert!(error.get_ref().unwrap().downcast_ref::<AclDrop>().is_some());
        assert!(ctx.report_acl_drop(&error, false));
        assert!(ctx.pending_flist_diagnostics.is_empty());
        assert_eq!(ctx.io_error() & IOERR_GENERAL, IOERR_GENERAL);
    }

    /// A missing stash is not an error under `--fake-super`: the entry is
    /// listed with the empty ACL and keeps no copy.
    #[test]
    fn missing_fake_super_stash_keeps_the_entry() {
        let dir = TempDir::new().unwrap();
        let (path, meta) = file(dir.path(), "f", 0o644);
        let entry = create(&generator(true), &path, "f", &meta).unwrap();
        assert!(entry.sender_acl_slot().is_none());
    }

    /// An ACL that is just the entry's mode is not stored, so a plain tree
    /// costs no memory; one that differs is kept for the writer, which must
    /// send what was read rather than what the mode implies.
    #[test]
    fn only_an_acl_that_differs_from_the_mode_is_kept() {
        let dir = TempDir::new().unwrap();
        let ctx = generator(false);
        let (plain, plain_meta) = file(dir.path(), "plain", 0o644);
        assert!(
            create(&ctx, &plain, "plain", &plain_meta)
                .unwrap()
                .sender_acl_slot()
                .is_none()
        );
        let (changed, listed_meta) = file(dir.path(), "changed", 0o644);
        std::fs::set_permissions(&changed, std::fs::Permissions::from_mode(0o600)).unwrap();
        let entry = create(&ctx, &changed, "changed", &listed_meta).unwrap();
        let slot = entry.sender_acl_slot().expect("read ACL kept");
        let table = ctx.sender_acl_table.borrow();
        let (access, default) = table.get(slot).unwrap();
        assert_eq!(*access, protocol::acl::RsyncAcl::from_mode(0o600));
        assert!(default.is_none());
    }

    /// Entries with equal ACLs share one stored copy, as upstream holds one
    /// per distinct ACL for the run; a different ACL gets its own slot. A
    /// copy per entry grows the sender's memory with the tree.
    #[test]
    fn equal_acls_share_one_stored_copy() {
        let dir = TempDir::new().unwrap();
        let ctx = generator(false);
        let slots: Vec<u32> = [("a", 0o600), ("b", 0o600), ("c", 0o640)]
            .into_iter()
            .map(|(name, mode)| {
                let (path, listed) = file(dir.path(), name, 0o644);
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                create(&ctx, &path, name, &listed)
                    .unwrap()
                    .sender_acl_slot()
                    .expect("read ACL kept")
            })
            .collect();
        assert_eq!(slots[0], slots[1]);
        assert_ne!(slots[0], slots[2]);
        assert_eq!(ctx.sender_acl_table.borrow().slots.len(), 2);
    }
    /// A directory carries a default ACL slot; with none set it is the
    /// implied one and nothing is stored.
    #[test]
    fn plain_directory_keeps_no_acl_copy() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("d");
        std::fs::create_dir(&sub).unwrap();
        let meta = fast_io::EntryMetadata::from(std::fs::symlink_metadata(&sub).unwrap());
        let entry = create(&generator(false), &sub, "d", &meta).unwrap();
        assert!(entry.is_dir());
        assert!(entry.sender_acl_slot().is_none());
    }
}
