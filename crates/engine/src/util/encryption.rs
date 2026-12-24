//! The notice for a copy that lost the encryption of its source.
//!
//! No upstream counterpart: rsync knows no encrypted files.

use std::path::Path;

/// Warns that the file `path` holds in plain text what its source holds
/// encrypted (EFS), because the file system there cannot encrypt.
pub(crate) fn warn_not_encrypted(path: &Path) {
    logging::emit_warning(format!(
        "WARNING: {} is not encrypted at the destination, its source is",
        path.display()
    ));
}
