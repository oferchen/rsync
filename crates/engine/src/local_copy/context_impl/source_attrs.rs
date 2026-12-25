// The sender half's single read of an entry's ACL and xattrs, and the slot
// that carries them to the receiver half's apply.
impl CopyContext<'_> {
    /// Reads `source`'s ACL and xattrs under `-A`/`-X` as the sender half
    /// lists the entry, or reports the failed read and returns `None` so the
    /// caller drops the entry.
    ///
    /// `metadata` is the entry as listed (followed under `-L`); `name` is the
    /// name upstream's `get_acl` message prints.
    ///
    /// upstream: flist.c:2054-2091 send_file_name() - get_acl() then
    /// get_xattr(), each failure `io_error |= IOERR_GENERAL; return NULL`.
    pub(crate) fn read_source_attrs(
        &mut self,
        source: &Path,
        metadata: &fs::Metadata,
        name: &Path,
    ) -> Option<SourceAttrs> {
        #[allow(unused_mut)] // REASON: filled only with -A/-X support compiled in
        let mut attrs = SourceAttrs::default();
        #[cfg(all(target_os = "linux", feature = "acl"))]
        if self.acls_enabled() && !metadata.file_type().is_symlink() {
            use std::os::unix::fs::PermissionsExt;
            match ::metadata::LocalAcls::read(
                source,
                metadata.permissions().mode(),
                metadata.is_dir(),
                self.options.sender_half().fake_super_enabled(),
            ) {
                Ok(acls) => attrs.acls = Some(acls),
                Err(error) => {
                    logging::escape::eprint_terminal_fmt(format_args!(
                        "rsync: [sender] get_acl: sys_acl_get_file({}, {}): {}",
                        name.display(),
                        error.acl_type(),
                        crate::local_copy::upstream_io_error(&error.error)
                    ));
                    self.record_flist_io_error();
                    return None;
                }
            }
        }
        #[cfg(all(any(unix, windows), feature = "xattr"))]
        if self.xattrs_enabled() {
            match self.read_source_xattrs(source) {
                Ok(list) => attrs.xattrs = Some(list),
                Err(error) => {
                    let line = error
                        .get_xattr_text(&logging::full_fname(source))
                        .map_or_else(
                            || error.to_string(),
                            |(call, cause)| {
                                format!("{call}: {}", crate::local_copy::upstream_io_error(cause))
                            },
                        );
                    logging::escape::eprint_terminal_fmt(format_args!("rsync: [sender] {line}"));
                    self.record_flist_io_error();
                    return None;
                }
            }
        }
        let _ = (source, metadata, name);
        Some(attrs)
    }

    /// The sender's xattr list for `source`, shaped by the sender side of any
    /// `x` filter rule.
    ///
    /// The path is never followed: a link copied as its referent (`-L`,
    /// `--copy-unsafe-links`) contributes the link's own xattrs, as upstream's
    /// sender lists and reads through `sys_llistxattr`/`sys_lgetxattr`.
    ///
    /// upstream: xattrs.c:rsync_xal_get() with `am_sender` set; xattrs.c:162,200.
    #[cfg(all(any(unix, windows), feature = "xattr"))]
    fn read_source_xattrs(
        &self,
        source: &Path,
    ) -> Result<protocol::xattr::XattrList, ::metadata::MetadataError> {
        let rules = self
            .filter_program
            .as_ref()
            .filter(|program| program.has_xattr_rules());
        let sender_filter = rules.map(|program| {
            move |name: &str| program.allows_xattr(name, ::filters::XattrSide::Sender)
        });
        ::metadata::read_xattrs_for_wire(
            source,
            &::metadata::XattrSendOptions {
                role: ::metadata::XattrRole::Sender,
                follow_symlinks: false,
                // upstream: xattrs.c:249 - the sender reads every namespace but
                // system.*, whoever it runs as; `am_root < 0` strips the
                // `user.rsync.` disguise (xattrs.c:537-545).
                am_root: self.options.sender_half().am_root_level(),
                // The local-copy options carry `-X` as a bool. upstream: xattrs.c:274.
                preserve_xattrs: 1,
                filter: sender_filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool),
                checksum_seed: 0,
            },
        )
    }

    /// Hands the receiver half the values the sender half read for the entry
    /// it is about to copy.
    pub(crate) fn set_entry_attrs(&mut self, attrs: SourceAttrs) {
        self.entry_attrs = attrs;
    }

    /// Sets the checksum a batch records for the current entry.
    pub(crate) fn set_entry_checksum(&mut self, checksum: Option<checksums::parallel::FileDigest>) {
        self.entry_attrs.checksum = checksum;
    }

    /// Records the file opened to copy the current entry, which is the file
    /// `--remove-source-files` may remove.
    pub(crate) fn note_opened_source(&mut self, opened: &fs::Metadata) {
        self.entry_attrs.opened = fast_io::InodeId::of(opened);
    }

    /// As [`Self::note_opened_source`], for a clone that never read `opened`'s
    /// metadata; costs one `fstat`, only under `--remove-source-files`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn note_cloned_source(&mut self, opened: &fs::File) {
        if self.remove_source_files_enabled()
            && let Ok(metadata) = opened.metadata()
        {
            self.note_opened_source(&metadata);
        }
    }

    /// Takes the current entry's values, leaving none behind.
    pub(crate) fn take_entry_attrs(&mut self) -> SourceAttrs {
        std::mem::take(&mut self.entry_attrs)
    }

    /// The current entry's values.
    pub(crate) const fn entry_attrs(&self) -> &SourceAttrs {
        &self.entry_attrs
    }
}
