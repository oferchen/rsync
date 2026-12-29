//! Reading the daemon's operator-supplied auxiliary files.
//!
//! The daemon reads several files named by the operator rather than by a peer -
//! the config file itself, any `&include`/`&merge` it pulls in, `motd file`, and
//! `secrets file`. All of them are read by a process that is typically root and
//! before (or during) the privilege drop, so a symlink planted at any component
//! of those paths redirects a privileged read to a file the operator never
//! named. Upstream closes this with one primitive applied at every such open.
//!
//! # Upstream Reference
//!
//! - `syscall.c:861` `open_no_attacker_symlinks()` - walk each
//!   component without following it; follow a symlink only when it is owned by
//!   uid 0 or our euid, refuse any other-uid one (`syscall.c:665`).
//! - `params.c:603` - the config file (and its includes).
//! - `clientserver.c` `exchange_protocols()` - `motd file`.
//! - `authenticate.c:212` - `secrets file`.

use std::fs::File;
use std::io;
use std::path::Path;

/// Read an operator-named daemon file, refusing an attacker-owned symlink.
///
/// Wraps [`fast_io::operator_read_to_string`] so the single platform seam lives
/// here rather than at each call site. On non-Unix targets the ownership walk
/// has no meaning (there is no `st_uid` to trust) and this degrades to a plain
/// read of the stored value resolved as Cygwin opens it
/// (`crate::posix_path`), matching how the rest of the tree gates `fast_io`'s
/// operator-path helpers.
pub(crate) fn read_to_string(path: &Path) -> io::Result<String> {
    #[cfg(unix)]
    {
        fast_io::operator_read_to_string(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::read_to_string(crate::posix_path::resolve_daemon_path(path)?)
    }
}

/// Opens an operator-named daemon file, with the checks of [`read_to_string`].
///
/// For content that is bytes and not text, such as the `motd file`.
pub(crate) fn open_read(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        fast_io::operator_open_read(path)
    }
    #[cfg(not(unix))]
    {
        File::open(crate::posix_path::resolve_daemon_path(path)?)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Operator files are resolved when read, so a value that names nothing
    /// fails the read with not-found, the native counterpart of Cygwin's
    /// `ENOENT` (mount.cc:749-750).
    #[test]
    fn a_value_that_names_nothing_fails_the_read_as_not_found() {
        let error =
            read_to_string(Path::new("/cygdrive/cd/rsyncd.conf")).expect_err("names nothing");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    }
}
