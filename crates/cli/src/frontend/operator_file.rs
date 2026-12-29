//! Opening the client's operator-supplied auxiliary files.
//!
//! Several options name a file the *operator* chose rather than one a peer
//! requested - `--files-from`, `--exclude-from`/`--include-from`, a `merge`
//! rule, `--password-file`. Those paths may transit directories an attacker can
//! write, and a symlink planted at any component redirects the read to a file
//! the operator never named. Upstream closes this with one primitive applied at
//! every such open.
//!
//! This module is the crate's single platform seam for that primitive, so the
//! `cfg` is written once instead of once per option. It is deliberately *not*
//! hidden behind a cross-platform `fast_io` export: the walk is a security
//! control, and a silent fallback exported as if it were portable would make
//! its absence on non-Unix invisible to a reader of the call site.
//!
//! # Upstream Reference
//!
//! - `syscall.c:861` `open_no_attacker_symlinks()` - walk each
//!   component without following it; follow a symlink only when it is owned by
//!   uid 0 or our euid, refuse any other-uid one (`syscall.c:665`).
//! - `options.c:3184` - `--files-from`.
//! - `exclude.c:1698` - `--*clude-from` and `merge`.
//! - `authenticate.c:307` - `--password-file`.

use std::fs::File;
use std::io;
use std::path::Path;

/// Opens an operator-named file, refusing a component symlink owned by a uid
/// that is neither root nor our own.
///
/// On non-Unix targets the ownership walk has no meaning - there is no `st_uid`
/// to trust - so this degrades to a plain open, matching how the rest of the
/// tree gates `fast_io`'s operator-path helpers.
pub(crate) fn open_read(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        fast_io::operator_open_read(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

/// Opens a filter file through the same walk, additionally confined to the
/// session's root.
///
/// A filter file is the one operator path whose CONTENTS come back to a peer,
/// in "Unknown filter rule" errors, so an out-of-tree read is a disclosure and
/// not merely a wrong file. Ownership alone cannot stop it: a root-owned
/// symlink is trusted by the walk by design.
///
/// upstream: `exclude.c:1695-1699` - `parse_filter_file()` sets
/// `operator_path_resolve = 1` around its open, exempting only the daemon's own
/// `filter` / `include from` / `exclude from` parameters.
pub(crate) fn open_read_confined(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        fast_io::operator_open_read_confined(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

/// Opens an operator-named directory through the same walk, without reading it.
///
/// upstream: `syscall.c:919` `open_no_attacker_symlinks_dirfd()`.
pub(crate) fn open_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fast_io::operator_open_dir(path).map(drop)
    }
    #[cfg(not(unix))]
    {
        std::fs::read_dir(path).map(drop)
    }
}
