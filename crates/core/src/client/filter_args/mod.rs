//! Filter rules from an argv or a daemon module, parsed as upstream parses
//! them.
//!
//! upstream: options.c:1879-1915 (`--filter`, `--exclude`, `--include` and the
//! `-from` pair) and :1986-1995 (`-F`); clientserver.c:973-992 for a module's
//! directives. The client, a remote-shell server and a daemon all parse through
//! one parse_filter_str() (`filter_str`); only the `xflags` and where files
//! are read from differ.

mod apple_double;
mod build;
mod cvs;
mod directive;
mod filter_str;
mod merge;
mod module;
mod order;
mod parsing;
mod refusal;
mod server_argv;
mod sources;

#[cfg(test)]
mod tests;

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::client::FilterRuleSpec;
use crate::message::Role;

pub use build::{FilterInputs, build_filter_rules};
pub use module::{ModuleFilterDirectives, daemon_list_rules, module_filter_rules};
pub use order::FilterOrderToken;
pub use refusal::write_refusal;
pub use server_argv::server_argv_filter_rules;

/// Where the files that filter options name are read from.
///
/// upstream: `parse_filter_file()` (exclude.c:1616-1737) is one function for
/// every caller, but what its open may reach depends on who supplied the name.
/// The client and a remote-shell server open relative to their cwd through
/// the ownership walk; a daemon resolves beneath its module and gates the open
/// on the module's own rules. That part belongs to the caller.
pub trait FilterFileSource {
    /// The directory a relative merge-file name resolves against, upstream's
    /// `dirbuf`: empty for the client and a remote-shell server (the name
    /// stays cwd-relative), the module root for a daemon.
    fn base_dir(&self) -> PathBuf;

    /// Upstream's `who_am_i()` for the process parsing these rules, which a
    /// refusal that names its process carries (exclude.c:1634-1638).
    fn who(&self) -> Role;

    /// The path a merge-file `name` resolves to and is reported under:
    /// upstream's parse_merge_name() result.
    ///
    /// The default is the unsanitized form the client and a remote-shell
    /// server use. A name with no slash stays as given, so it opens from the
    /// cwd (exclude.c:704-715). Any other relative name is joined onto
    /// `base_dir`, and the result is cleaned with
    /// `clean_fname(CFN_COLLAPSE_DOT_DOT_DIRS)`, so `merge a/b/../test` opens
    /// `a/test` even when `a/b` does not exist (exclude.c:730-747).
    fn merge_path(&self, name: &Path, base_dir: &Path) -> PathBuf {
        let has_slash = name.as_os_str().as_encoded_bytes().contains(&b'/');
        let joined = if name.is_absolute() || !has_slash {
            name.to_path_buf()
        } else {
            base_dir.join(name)
        };
        filters::collapse_dot_dot_dirs(&joined)
    }

    /// Opens `path` for reading; `-` names standard input.
    ///
    /// `list` is the list this parse has built so far, upstream's `listp`.
    /// While a daemon parses its module's own directives that list IS
    /// `daemon_filter_list`, which gates the open (exclude.c:1654-1679).
    ///
    /// # Errors
    ///
    /// The open failed. The parser reports it as upstream's open failure
    /// under `XFLG_FATAL_ERRORS` (exclude.c:1721-1738).
    fn open(
        &self,
        path: &Path,
        kind: FilterFileKind,
        list: &[FilterRuleSpec],
    ) -> io::Result<Box<dyn Read>>;
}

/// A filter file that opened and could not be read: its first read fails with
/// the error. For a [`FilterFileSource`] that meets the error in its open.
pub struct UnreadFile(Option<io::Error>);

impl UnreadFile {
    /// A file that was read and failed with `error`.
    #[must_use]
    pub const fn new(error: io::Error) -> Self {
        Self(Some(error))
    }
}

impl Read for UnreadFile {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        self.0.take().map_or(Ok(0), Err)
    }
}

/// What a filter file is opened for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterFileKind {
    /// A `--exclude-from` / `--include-from` list (options.c:1895-1914).
    RuleList,
    /// A `merge` rule's file (exclude.c:1581-1590).
    MergeFile,
}

/// A source for the parser's own tests: the cwd, with a standard input the
/// test can fill.
#[cfg(test)]
pub(crate) struct TestFiles;

#[cfg(test)]
thread_local! {
    static TEST_STDIN: std::cell::RefCell<Option<Vec<u8>>> = const {
        std::cell::RefCell::new(None)
    };
}

/// Sets what [`TestFiles`] reads for `-`.
#[cfg(test)]
pub(crate) fn set_filter_stdin_input(data: Vec<u8>) {
    TEST_STDIN.with(|slot| *slot.borrow_mut() = Some(data));
}

#[cfg(test)]
impl FilterFileSource for TestFiles {
    fn base_dir(&self) -> PathBuf {
        PathBuf::new()
    }

    fn who(&self) -> Role {
        Role::Client
    }

    fn open(
        &self,
        path: &Path,
        _kind: FilterFileKind,
        _list: &[FilterRuleSpec],
    ) -> io::Result<Box<dyn Read>> {
        if path == Path::new("-") {
            let data = TEST_STDIN
                .with(|slot| slot.borrow_mut().take())
                .unwrap_or_default();
            return Ok(Box::new(io::Cursor::new(data)));
        }
        Ok(Box::new(std::fs::File::open(path)?))
    }
}
