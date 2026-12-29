//! The files a CLI filter option names, read the way the client reads them.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use core::client::FilterRuleSpec;
use core::client::filter_args::{FilterFileKind, FilterFileSource};
use core::message::Role;

/// Opens the client's (and a remote-shell server's) filter files: relative to
/// the cwd, through the ownership walk, and standard input for `-`.
///
/// upstream: `exclude.c:1695-1699` - `parse_filter_file()` opens with
/// `operator_path_resolve` set, and reads `stdin` for a name of `-`.
pub(crate) struct ProcessFilterFiles {
    /// The process parsing the rules: the client, or a remote-shell server.
    pub(crate) who: Role,
}

impl FilterFileSource for ProcessFilterFiles {
    /// Empty, so a relative merge name stays relative: opened from the cwd and
    /// reported as the operator spelled it, cleaned.
    ///
    /// upstream: exclude.c:737-747 parse_merge_name() prepends `dirbuf`, which
    /// set_filter_dir() has not filled while the options are parsed, so
    /// `-f '. sub/../nope'` fails as `failed to open exclude file nope`.
    fn base_dir(&self) -> PathBuf {
        PathBuf::new()
    }

    fn who(&self) -> Role {
        self.who
    }

    fn open(
        &self,
        path: &Path,
        _kind: FilterFileKind,
        _list: &[FilterRuleSpec],
    ) -> io::Result<Box<dyn Read>> {
        if path == Path::new("-") {
            #[cfg(test)]
            if let Some(data) = TEST_STDIN.with(|slot| slot.borrow_mut().take()) {
                return Ok(Box::new(io::Cursor::new(data)));
            }
            return Ok(Box::new(io::stdin()));
        }
        // `.`, `..` and `/` name a directory, which upstream opens and then
        // fails to read. The walk opens it as a location only, so the error its
        // first read has is made here.
        if path.file_name().is_none() {
            crate::frontend::operator_file::open_dir(path)?;
            return Ok(directory_contents());
        }
        Ok(Box::new(
            crate::frontend::operator_file::open_read_confined(path)?,
        ))
    }
}

/// What reading an opened directory as a file gives.
#[cfg(unix)]
fn directory_contents() -> Box<dyn Read> {
    let error = io::Error::from_raw_os_error(fast_io::errno::EISDIR);
    Box::new(core::client::filter_args::UnreadFile::new(error))
}

/// Windows does not open a directory as a file, so it has no read error.
#[cfg(not(unix))]
fn directory_contents() -> Box<dyn Read> {
    Box::new(io::empty())
}

#[cfg(test)]
thread_local! {
    static TEST_STDIN: std::cell::RefCell<Option<Vec<u8>>> = const {
        std::cell::RefCell::new(None)
    };
}

/// Sets what [`ProcessFilterFiles`] reads for `-` in this test thread.
#[cfg(test)]
pub(crate) fn set_filter_stdin_input(data: Vec<u8>) {
    TEST_STDIN.with(|slot| *slot.borrow_mut() = Some(data));
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT_FILES: ProcessFilterFiles = ProcessFilterFiles { who: Role::Client };

    /// `-f '. ..'` names a directory like any other. It opens, and the failed
    /// read ends the run; an empty file would drop the rules the user asked for.
    ///
    /// upstream: exclude.c parse_filter_file() - getc() fails with EISDIR.
    #[cfg(unix)]
    #[test]
    fn a_merge_name_without_a_final_component_opens_and_is_not_read() {
        for name in [".", ".."] {
            let mut reader = CLIENT_FILES
                .open(Path::new(name), FilterFileKind::MergeFile, &[])
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let error = reader.read_to_end(&mut Vec::new()).expect_err(name);
            let errno = error.raw_os_error();
            assert_eq!(errno, Some(fast_io::errno::EISDIR), "{name}");
        }
    }

    /// A directory that does not exist is still an open failure. The name
    /// is missing both where `..` is walked (Unix) and where it is resolved
    /// lexically (Windows collapses `nosuch\sub\..` to `nosuch`).
    #[test]
    fn a_missing_directory_name_still_fails_to_open() {
        let temp = test_support::create_tempdir();
        let missing = temp.path().join("nosuch").join("sub").join("..");
        assert!(
            CLIENT_FILES
                .open(&missing, FilterFileKind::MergeFile, &[])
                .is_err()
        );
    }
}
