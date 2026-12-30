//! Filename reading, compression, validation, and encoding conversion.
//!
//! Handles the rsync wire format for filenames, including common-prefix
//! compression between consecutive entries, iconv encoding conversion,
//! and security validation (dot-dot rejection, absolute path handling).
//!
//! # Upstream Reference
//!
//! - `flist.c:recv_file_entry()` lines 1089-1129 for name reading
//! - `util1.c:1256`: `clean_fname()` with `CFN_REFUSE_DOT_DOT_DIRS`
//! - `flist.c:1097-1101`: pathname safety check

use std::io::{self, Read};

use crate::codec::ProtocolCodec;
use crate::flist::flags::FileFlags;
use crate::wire::file_entry_decode::{MAXPATHLEN, name_overflow_error};

use super::FileListReader;

impl FileListReader {
    /// Reads the file name with path compression.
    ///
    /// The rsync wire format compresses file names by sharing a common prefix
    /// with the previous entry. If `XMIT_SAME_NAME` is set, a `same_len` byte
    /// indicates how many bytes to reuse from the previous name.
    ///
    /// # Wire Format
    ///
    /// - If `XMIT_SAME_NAME`: read u8 as `same_len`
    /// - If `XMIT_LONG_NAME`: read via codec (4-byte LE for proto < 30, varint for >= 30)
    /// - Read `suffix_len` bytes as the name suffix
    /// - Concatenate: `prev_name[..same_len] + suffix`
    ///
    /// Returns the name and its `same_len`.
    pub(super) fn read_name<R: Read + ?Sized>(
        &mut self,
        reader: &mut R,
        flags: FileFlags,
    ) -> io::Result<(Vec<u8>, usize)> {
        let same_len = if flags.same_name() {
            let mut byte = [0u8; 1];
            reader.read_exact(&mut byte)?;
            byte[0] as usize
        } else {
            0
        };

        // upstream: flist.c:1060-1063 - XMIT_LONG_NAME uses read_varint30()
        // which dispatches to read_int (4-byte LE) for protocol < 30,
        // read_varint for protocol >= 30
        let suffix_len = if flags.long_name() {
            self.codec.read_long_name_len(reader)?
        } else {
            let mut byte = [0u8; 1];
            reader.read_exact(&mut byte)?;
            byte[0] as usize
        };

        if same_len > self.state.prev_name().len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "same_len {} exceeds previous name length {}",
                    same_len,
                    self.state.prev_name().len()
                ),
            ));
        }

        // upstream: flist.c:1065 `l2 >= MAXPATHLEN - l1` overflow exit. Phrased
        // as upstream phrases it rather than as a sum: `same_len` came from one
        // wire byte, so `MAXPATHLEN - same_len` cannot underflow and the sum of
        // a byte and a varint cannot wrap - the separate checked_add arm this
        // replaces was unreachable, and it spoke with a second voice.
        if suffix_len >= MAXPATHLEN - same_len {
            return Err(name_overflow_error(
                flags.to_u32(),
                same_len,
                suffix_len,
                self.state.prev_name(),
            ));
        }

        let mut name = Vec::with_capacity(same_len + suffix_len);
        name.extend_from_slice(&self.state.prev_name()[..same_len]);

        if suffix_len > 0 {
            let start = name.len();
            name.resize(start + suffix_len, 0);
            reader.read_exact(&mut name[start..])?;
        }

        self.state.update_name(&name);

        Ok((name, same_len))
    }

    /// Applies iconv encoding conversion to a filename.
    ///
    /// When `--iconv` is used, filenames are converted from the remote encoding
    /// to the local encoding using the strict converter. A name that cannot be
    /// represented in the local charset is reported, records `IOERR_GENERAL`
    /// (exit 23), and is emptied - exactly mirroring upstream. The entry itself
    /// remains in the file list (only its name becomes empty) so the receiver's
    /// ndx stays aligned with the sender's.
    ///
    /// # Upstream Reference
    ///
    /// `flist.c:1086-1093` `recv_file_entry()` runs the freshly-read filename
    /// through `iconvbufs(ic_recv, ..., ICB_INIT)` (strict). On failure upstream
    /// sets `io_error |= IOERR_GENERAL`, prints `[%s] cannot convert filename:
    /// %s (%s)` via `FERROR_UTF8`, and sets `outbuf.len = 0` so the name becomes
    /// empty (`thisname[0] = '\0'`). We reproduce that byte-for-byte.
    ///
    /// The prefix-compression buffer (`lastname` / `state.prev_name()`)
    /// intentionally retains the wire bytes so subsequent entries can share
    /// the prefix before any conversion is applied.
    pub(super) fn apply_encoding_conversion(&mut self, name: Vec<u8>) -> io::Result<Vec<u8>> {
        if self.iconv.is_none() {
            return Ok(name);
        }

        // Safe: `self.iconv` was just checked to be `Some`.
        let converter = self.iconv.as_ref().expect("iconv present");
        match converter.remote_to_local(&name) {
            Ok(converted) => Ok(converted.into_owned()),
            Err(error) => {
                // upstream: flist.c:1088-1091 - the FERROR_UTF8 message, which
                // a server sends to its client, then `outbuf.len = 0` empties
                // the name.
                logging::emit_line(
                    logging::LogCode::ErrorUtf8,
                    &crate::iconv::cannot_convert_filename_message(
                        self.list_role().as_str(),
                        &name,
                        error.fault,
                    ),
                );
                // upstream: flist.c:1087 sets `io_error |= IOERR_GENERAL` with
                // no `ignore_errors` check, so this is a LOCAL error and is
                // never suppressed by --ignore-errors. This is the FILENAME
                // conversion arm (the `cannot convert filename` rprintf at
                // :1089), not the symlink-data arm at :1564 which sets the same
                // flag - the anchor alone cannot tell them apart.
                self.local_io_error |= crate::io_error::IOERR_GENERAL;
                Ok(Vec::new())
            }
        }
    }

    /// Cleans and validates a filename received from the sender.
    ///
    /// Mirrors upstream `clean_fname(thisname, CFN_REFUSE_DOT_DOT_DIRS)` followed
    /// by the leading-slash check at flist.c:1097-1101. Performs in-place on a byte
    /// buffer to avoid allocations on the common (clean) path.
    ///
    /// Normalization:
    /// - Collapses duplicate slashes (`a//b` -> `a/b`)
    /// - Removes interior `.` components (`a/./b` -> `a/b`)
    /// - Strips trailing slashes (`a/b/` -> `a/b`)
    /// - Replaces empty result with `.`
    ///
    /// Validation:
    /// - Rejects any `..` path component (always, regardless of mode)
    /// - Rejects leading `/` when `relative_paths` is false
    /// - Strips leading slashes when `relative_paths` is true
    /// - On Windows, rejects a name that would leave the destination there
    ///   (see `leaves_windows_destination`), always
    ///
    /// # Upstream Reference
    ///
    /// - `util1.c:1256`: `clean_fname()` with `CFN_REFUSE_DOT_DOT_DIRS`
    /// - `flist.c:1097-1101`: pathname safety check after `clean_fname`
    pub(super) fn clean_and_validate_name(&self, name: Vec<u8>) -> io::Result<Vec<u8>> {
        if name.is_empty() {
            return Ok(name);
        }

        // Fast path: most names from a well-behaved sender need no cleaning.
        if !needs_cleaning(&name) {
            if !self.relative_paths && name[0] == b'/' {
                // upstream: flist.c:1100 exit_cleanup(RERR_UNSUPPORTED); the
                // `Unsupported` kind maps to exit 4, not StreamIo(12).
                return Err(unsafe_pathname(&name));
            }
            #[cfg(windows)]
            if leaves_windows_destination(&name) {
                return Err(unsafe_pathname(&name));
            }
            return Ok(name);
        }

        // Slow path: normalize and validate.
        let mut out = Vec::with_capacity(name.len());
        let anchored = name[0] == b'/';

        // upstream: flist.c:1098 - reject absolute paths when not --relative
        if anchored && !self.relative_paths {
            // upstream: flist.c:1100 exit_cleanup(RERR_UNSUPPORTED) -> exit 4.
            return Err(unsafe_pathname(&name));
        }

        // Skip all leading slashes for --relative mode.
        // Non-relative absolute paths were rejected above.
        let start = if anchored {
            name.iter().position(|&b| b != b'/').unwrap_or(name.len())
        } else {
            0
        };

        let mut i = start;
        while i < name.len() {
            // Skip duplicate slashes
            if name[i] == b'/' {
                i += 1;
                continue;
            }

            // Check for `.` or `..` components
            if name[i] == b'.' {
                let next = name.get(i + 1).copied();
                // Single `.` component: skip it
                if next == Some(b'/') || next.is_none() {
                    i += if next.is_some() { 2 } else { 1 };
                    continue;
                }
                // `..` component: always reject
                // upstream: util1.c:1295-1300 CFN_REFUSE_DOT_DOT_DIRS
                if next == Some(b'.') {
                    let after = name.get(i + 2).copied();
                    if after == Some(b'/') || after.is_none() {
                        // upstream: flist.c:1100 exit_cleanup(RERR_UNSUPPORTED) -> exit 4.
                        return Err(unsafe_pathname(&name));
                    }
                }
            }

            // Copy this path component
            if !out.is_empty() {
                out.push(b'/');
            }
            while i < name.len() && name[i] != b'/' {
                out.push(name[i]);
                i += 1;
            }
            if i < name.len() {
                i += 1; // skip the slash
            }
        }

        // upstream: util1.c:1326-1327 - empty result becomes "."
        if out.is_empty() {
            out.push(b'.');
        }

        // Tested on the cleaned name: `./C:/x`, or `/C:/x` under `--relative`,
        // has its drive in front only now.
        #[cfg(windows)]
        if leaves_windows_destination(&out) {
            return Err(unsafe_pathname(&name));
        }

        Ok(out)
    }
}

/// upstream: flist.c:1099-1100 - the refusal, then
/// `exit_cleanup(RERR_UNSUPPORTED)`; the `Unsupported` kind maps to exit 4.
fn unsafe_pathname(name: &[u8]) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "ABORTING due to unsafe pathname from sender: {}",
            String::from_utf8_lossy(name)
        ),
    )
}

/// Whether Windows would resolve a cleaned name outside the destination.
///
/// Win32 paths take `\` as a separator too, so a `..` between any two
/// separators climbs, and joining a name that starts with `\` (rooted, UNC,
/// `\\?\`) or with a drive and a separator drops the destination. `a\b` stays
/// below it. A drive letter without a separator (`C:foo`) is an ordinary name:
/// `FileEntry::from_raw_bytes` stores its colon as a private-use character.
///
/// upstream: no counterpart. Its Windows build runs on Cygwin, which treats
/// `C:\x` and `\\srv\x` as absolute and `C:foo` as a file name.
#[cfg(any(windows, test))]
pub(super) fn leaves_windows_destination(name: &[u8]) -> bool {
    let is_separator = |b: &u8| matches!(b, b'/' | b'\\');
    let absolute = match name {
        [b'\\', ..] => true,
        [drive, b':', next, ..] => drive.is_ascii_alphabetic() && is_separator(next),
        _ => false,
    };
    absolute || name.split(is_separator).any(|part| part == b"..")
}

/// Returns true if a filename needs normalization or contains unsafe components.
///
/// Checks for patterns that `clean_and_validate_name` would modify:
/// leading slashes, duplicate slashes, `.` or `..` path components.
/// This allows a fast bypass for the common case of well-formed names.
fn needs_cleaning(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }

    // Leading slash requires stripping or rejection
    if name[0] == b'/' {
        return true;
    }

    let mut i = 0;
    while i < name.len() {
        // Duplicate slashes
        if name[i] == b'/' {
            if i + 1 < name.len() && name[i + 1] == b'/' {
                return true;
            }
            i += 1;
            continue;
        }

        // Check for `.` or `..` at component start
        if name[i] == b'.' {
            let at_start = i == 0 || name[i - 1] == b'/';
            if at_start {
                let next = name.get(i + 1).copied();
                // "." component
                if next == Some(b'/') || next.is_none() {
                    return true;
                }
                // ".." component
                if next == Some(b'.') {
                    let after = name.get(i + 2).copied();
                    if after == Some(b'/') || after.is_none() {
                        return true;
                    }
                }
            }
        }

        i += 1;
    }

    // Trailing slash
    name[name.len() - 1] == b'/'
}
