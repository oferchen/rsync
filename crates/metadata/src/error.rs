//! [`MetadataError`] type used by every fallible operation in the crate.
//!
//! Pairs a static context string, the affected path, and the underlying
//! [`io::Error`] so higher layers can render upstream-compatible diagnostics.

use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Context of a failed ownership change that alters the owner.
pub(crate) const CHOWN_CONTEXT: &str = "preserve ownership";

/// Context of a failed ownership change that alters only the group.
pub(crate) const CHGRP_CONTEXT: &str = "preserve group";

/// Context of a directory whose owner bits could not be raised for the transfer.
pub(crate) const MODIFY_PERMISSIONS_CONTEXT: &str = "modify permissions";

/// Context of a failed xattr name listing.
pub(crate) const LIST_XATTR_CONTEXT: &str = "list extended attributes";

/// Context of a failed xattr value read; the source error is a
/// [`NamedXattrError`] carrying the attribute's name.
pub(crate) const READ_XATTR_CONTEXT: &str = "read extended attribute";

/// A failed read of one named extended attribute.
///
/// Displays as the underlying error, so a [`MetadataError`] wrapping it reads
/// as before; the name is kept for the sender's diagnostic.
#[derive(Debug)]
pub(crate) struct NamedXattrError {
    pub(crate) name: Vec<u8>,
    pub(crate) source: io::Error,
}

impl std::fmt::Display for NamedXattrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(f)
    }
}

impl std::error::Error for NamedXattrError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Error produced when metadata preservation fails.
#[derive(Debug, Error)]
#[error(
    "failed to {context} '{}': {}",
    path.display(),
    logging::upstream_errno_text(source)
)]
pub struct MetadataError {
    context: &'static str,
    path: PathBuf,
    #[source]
    source: io::Error,
}

impl MetadataError {
    /// Creates a new [`MetadataError`] from the supplied context, path, and source error.
    pub(crate) fn new(context: &'static str, path: &Path, source: io::Error) -> Self {
        Self {
            context,
            path: path.to_path_buf(),
            source,
        }
    }

    /// Returns the operation being performed when the error occurred.
    #[must_use]
    pub const fn context(&self) -> &'static str {
        self.context
    }

    /// Returns the path involved in the failing operation.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the underlying [`io::Error`] that triggered this failure.
    #[must_use]
    pub const fn source_error(&self) -> &io::Error {
        &self.source
    }

    /// Relabels the failing operation, keeping the path and source error.
    #[cfg(unix)]
    pub(crate) fn with_context(mut self, context: &'static str) -> Self {
        self.context = context;
        self
    }

    /// Renders the call upstream's sender names when reading a source's xattrs
    /// fails, given the caller's `full_fname()` rendering of the path, with the
    /// error whose `strerror`/errno the caller appends.
    ///
    /// Returns `None` for any failure other than an xattr listing or read.
    ///
    /// # Upstream Reference
    ///
    /// - `xattrs.c:get_xattr_names()` - `"get_xattr_names: llistxattr(%s,%s)
    ///   failed"` with the 1024-byte first buffer
    /// - `xattrs.c:get_xattr_data()` - `"get_xattr_data: lgetxattr(%s,\"%s\",0)
    ///   failed"`
    #[must_use]
    pub fn get_xattr_text(&self, full_fname: &str) -> Option<(String, &io::Error)> {
        match self.context {
            LIST_XATTR_CONTEXT => Some((
                format!("get_xattr_names: llistxattr({full_fname},1024) failed"),
                &self.source,
            )),
            READ_XATTR_CONTEXT => {
                let named = self.source.get_ref()?.downcast_ref::<NamedXattrError>()?;
                Some((
                    format!(
                        "get_xattr_data: lgetxattr({full_fname},\"{}\",0) failed",
                        String::from_utf8_lossy(&named.name)
                    ),
                    &named.source,
                ))
            }
            _ => None,
        }
    }

    /// Renders the `rsyserr()` text upstream's `set_file_attrs()` prints for
    /// this failure, given the caller's `full_fname()` rendering of the path.
    ///
    /// Returns `None` for an operation `set_file_attrs()` has no `rsyserr()`
    /// arm for; the caller keeps its own rendering for those.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:697-699` - `"%s %s failed"` with `chown` or `chgrp`
    /// - `rsync.c:812` - `"failed to set times on %s"`
    /// - `rsync.c:845-847` - `"failed to set permissions on %s"`, for the `-p`
    ///   chmod and the `dest_mode()` one alike (rsync.c:838-844)
    /// - `log.c:779-780` - `rsyserr()` appends `": %s (%d)"`
    #[must_use]
    pub fn set_file_attrs_text(&self, full_fname: &str) -> Option<String> {
        let (operation, source) = self.set_file_attrs_call(full_fname)?;
        Some(format!(
            "{operation}: {}",
            logging::upstream_errno_text(source)
        ))
    }

    /// Renders the call `set_file_attrs()` names for this failure, without
    /// the errno suffix, with the error whose `strerror`/errno the caller
    /// appends - the shape of a generator `FERROR_XFER` list entry.
    ///
    /// Returns `None` for an operation `set_file_attrs()` has no `rsyserr()`
    /// arm for. The wording is [`Self::set_file_attrs_text`]'s.
    #[must_use]
    pub fn set_file_attrs_call(&self, full_fname: &str) -> Option<(String, &io::Error)> {
        let operation = match self.context {
            CHOWN_CONTEXT => format!("chown {full_fname} failed"),
            CHGRP_CONTEXT => format!("chgrp {full_fname} failed"),
            "preserve timestamps" | "preserve access time" => {
                format!("failed to set times on {full_fname}")
            }
            "preserve permissions" | "apply dest_mode" => {
                format!("failed to set permissions on {full_fname}")
            }
            // upstream: generator.c:2344-2346 - the raise after set_file_attrs()
            MODIFY_PERMISSIONS_CONTEXT => {
                format!("failed to modify permissions on {full_fname}")
            }
            _ => return None,
        };
        Some((operation, &self.source))
    }

    /// Reports whether upstream's `set_file_attrs()` has an `rsyserr()` arm
    /// for this failure: chown, chgrp, times or permissions. These are the
    /// operations [`Self::set_file_attrs_text`] renders.
    ///
    /// upstream: rsync.c:697-699, rsync.c:812, rsync.c:845-847 - each
    /// `rsyserr(FERROR_XFER, ...)`, then `goto cleanup`
    #[must_use]
    pub fn is_set_file_attrs_failure(&self) -> bool {
        matches!(
            self.context,
            CHOWN_CONTEXT
                | CHGRP_CONTEXT
                | "preserve timestamps"
                | "preserve access time"
                | "preserve permissions"
                | "apply dest_mode"
                | MODIFY_PERMISSIONS_CONTEXT
        )
    }

    /// Consumes the error and returns its constituent parts.
    #[must_use]
    pub fn into_parts(self) -> (&'static str, PathBuf, io::Error) {
        (self.context, self.path, self.source)
    }
}

#[cfg(test)]
mod tests {
    use super::MetadataError;
    use std::error::Error as _;
    use std::io;
    use std::path::Path;

    #[test]
    fn metadata_error_exposes_contextual_information() {
        let source = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let error = MetadataError::new("set xattr", Path::new("/tmp/file"), source);

        assert_eq!(error.context(), "set xattr");
        assert_eq!(error.path(), Path::new("/tmp/file"));
        assert_eq!(error.source_error().kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("set xattr"));
        assert!(error.source().is_some());

        let (context, path, inner) = error.into_parts();
        assert_eq!(context, "set xattr");
        assert_eq!(path, Path::new("/tmp/file"));
        assert_eq!(inner.kind(), io::ErrorKind::PermissionDenied);
    }

    /// Each `set_file_attrs()` arm keeps upstream's wording, because the peer
    /// renders the line verbatim and operators grep for the upstream text.
    #[cfg(unix)]
    #[test]
    fn set_file_attrs_text_uses_upstream_wording_per_operation() {
        let text = |context| {
            MetadataError::new(context, Path::new("/d/x"), io::Error::from_raw_os_error(1))
                .set_file_attrs_text("\"/d/x\"")
        };
        assert_eq!(
            text(super::CHOWN_CONTEXT).as_deref(),
            Some("chown \"/d/x\" failed: Operation not permitted (1)")
        );
        assert_eq!(
            text(super::CHGRP_CONTEXT).as_deref(),
            Some("chgrp \"/d/x\" failed: Operation not permitted (1)")
        );
        assert_eq!(
            text("preserve timestamps").as_deref(),
            Some("failed to set times on \"/d/x\": Operation not permitted (1)")
        );
        assert_eq!(
            text("preserve permissions").as_deref(),
            Some("failed to set permissions on \"/d/x\": Operation not permitted (1)")
        );
        assert_eq!(
            text("apply dest_mode").as_deref(),
            Some("failed to set permissions on \"/d/x\": Operation not permitted (1)")
        );
        assert_eq!(
            text(super::MODIFY_PERMISSIONS_CONTEXT).as_deref(),
            Some("failed to modify permissions on \"/d/x\": Operation not permitted (1)")
        );
        assert_eq!(text("set xattr"), None);
    }

    /// A receiver reports exactly the failures that have an upstream
    /// `rsyserr()` arm. If the predicate and the wording drift apart, a
    /// refusal is either dropped or printed in oc's own words.
    #[test]
    fn set_file_attrs_predicate_matches_the_worded_arms() {
        for context in [
            super::CHOWN_CONTEXT,
            super::CHGRP_CONTEXT,
            "preserve timestamps",
            "preserve access time",
            "preserve permissions",
            "apply dest_mode",
            super::MODIFY_PERMISSIONS_CONTEXT,
            "set xattr",
            "set acl",
        ] {
            let error =
                MetadataError::new(context, Path::new("/d/x"), io::Error::from_raw_os_error(1));
            assert_eq!(
                error.is_set_file_attrs_failure(),
                error.set_file_attrs_text("\"/d/x\"").is_some(),
                "{context}"
            );
        }
    }
}
