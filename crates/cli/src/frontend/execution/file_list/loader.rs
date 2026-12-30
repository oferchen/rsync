//! File list loading from readers and files.
//!
//! Handles reading `--files-from` entries from stdin, local files, or any
//! buffered reader. Supports both newline-delimited and null-terminated formats.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;

use core::{
    message::{Message, Role},
    rsync_error,
};

#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;

/// Why a `--files-from` list could not be loaded.
#[derive(Debug)]
pub(crate) enum FileListError {
    /// The list could not be opened: upstream refuses the option (exit 1).
    Open(Message),
    /// The open list could not be read, for example because it is a directory:
    /// upstream's transfer stops (exit 12, or 11 on a pull).
    Read(io::Error),
}

/// Loads operands referenced by `--files-from` arguments.
///
/// # Errors
///
/// [`FileListError::Open`] and [`FileListError::Read`] end the run with
/// different exit codes, as upstream opens the list while it parses its options
/// and reads it later.
///
/// When `zero_terminated` is `false`, the reader treats lines beginning with `#`
/// or `;` as comments, matching upstream rsync. Supplying `--from0` disables the
/// comment semantics so entries can legitimately start with those bytes.
pub(crate) fn load_file_list_operands(
    files: &[OsString],
    zero_terminated: bool,
) -> Result<Vec<OsString>, FileListError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();

    for path in files {
        if path.as_os_str() == OsStr::new("-") {
            let stdin = protocol::files_from_stdin().map_err(FileListError::Read)?;
            let mut reader = BufReader::new(stdin);
            read_file_list_from_reader(&mut reader, zero_terminated, &mut entries)
                .map_err(FileListError::Read)?;
            continue;
        }

        // upstream: options.c:3184 opens `--files-from` through
        // `open_no_attacker_symlinks()`. The list is an operator-supplied path
        // that may transit attacker-writable parents, so a planted symlink
        // would redirect the read to a file the operator never named.
        let path_buf = PathBuf::from(path);
        let display = path_buf.display().to_string();
        // upstream: options.c:3187-3189 - "failed to open files-from file %s: %s"
        // with strerror(errno) and no errno number.
        let file = crate::frontend::operator_file::open_read(&path_buf).map_err(|error| {
            let message = rsync_error!(
                1,
                format!(
                    "failed to open files-from file {}: {}",
                    display,
                    logging::upstream_strerror(&error)
                )
            );
            FileListError::Open(message.with_role(Role::Client))
        })?;
        let mut reader = BufReader::new(file);
        read_file_list_from_reader(&mut reader, zero_terminated, &mut entries)
            .map_err(FileListError::Read)?;
    }

    Ok(entries)
}

/// Reads file-list entries from `reader`, appending them to `entries`.
///
/// Splits on `\0` when `zero_terminated` is set, otherwise on newlines (with
/// trailing `\r` stripped). Comment lines starting with `#` or `;` are skipped
/// in both modes, matching upstream.
pub(crate) fn read_file_list_from_reader<R: BufRead>(
    reader: &mut R,
    zero_terminated: bool,
    entries: &mut Vec<OsString>,
) -> io::Result<()> {
    if zero_terminated {
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            let read = reader.read_until(b'\0', &mut buffer)?;
            if read == 0 {
                break;
            }

            if buffer.last() == Some(&b'\0') {
                buffer.pop();
            }

            // upstream: flist.c:2841 sets RL_DUMP_COMMENTS independent of
            // eol_nulls, and io.c:1554 read_line() strips leading '#'/';'
            // comment lines even with NUL delimiters. Strip them here too.
            if buffer
                .first()
                .is_some_and(|byte| matches!(byte, b'#' | b';'))
            {
                continue;
            }

            push_file_list_entry(&buffer, entries);
        }
        return Ok(());
    }

    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let bytes_read = reader.read_until(b'\n', &mut buffer)?;
        if bytes_read == 0 {
            break;
        }

        if buffer.last() == Some(&b'\n') {
            buffer.pop();
        }
        if buffer.last() == Some(&b'\r') {
            buffer.pop();
        }

        if buffer
            .first()
            .is_some_and(|byte| matches!(byte, b'#' | b';'))
        {
            continue;
        }

        push_file_list_entry(&buffer, entries);
    }

    Ok(())
}

/// Pushes a single file-list entry, dropping trailing `\r` and empty entries.
pub(super) fn push_file_list_entry(bytes: &[u8], entries: &mut Vec<OsString>) {
    if bytes.is_empty() {
        return;
    }

    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b'\r' {
        end -= 1;
    }

    if end > 0 {
        let trimmed = &bytes[..end];

        #[cfg(unix)]
        {
            if !trimmed.is_empty() {
                entries.push(OsString::from_vec(trimmed.to_vec()));
            }
        }

        #[cfg(not(unix))]
        {
            let text = String::from_utf8_lossy(trimmed).into_owned();
            if !text.is_empty() {
                entries.push(OsString::from(text));
            }
        }
    }
}
