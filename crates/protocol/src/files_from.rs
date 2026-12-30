//! Wire protocol for `--files-from` file list forwarding.
//!
//! When `--files-from` specifies a local file and the transfer is remote,
//! the client reads the file locally and forwards its contents over the
//! protocol connection as NUL-separated filenames. The sender process on
//! the remote end reads these filenames to build the file list.
//!
//! When `--files-from` specifies a remote file (`:path` prefix), the server
//! opens the file directly and reads it. No forwarding is needed.
//!
//! # Wire Format
//!
//! Filenames are sent as NUL-separated (`\0`) byte strings. CR and LF
//! characters in the source are converted to NUL. Multiple consecutive NUL
//! bytes are collapsed to a single NUL. The stream ends with a double-NUL
//! (`\0\0`) sentinel, or a single NUL if the last filename already ends
//! with NUL.
//!
//! # Charset Conversion
//!
//! When `--iconv` is configured and `--protect-args`/`--secluded-args` is in
//! effect, upstream rsync transcodes each NUL-separated entry: the writer
//! converts local-charset bytes to UTF-8 wire bytes, and the reader converts
//! UTF-8 wire bytes back to local-charset bytes. The conversion is applied
//! per entry so the NUL delimiters and double-NUL terminator stay verbatim.
//!
//! # Upstream Reference
//!
//! - `io.c:forward_filesfrom_data()` - reads from local fd and writes to socket
//! - `io.c:start_filesfrom_forwarding()` - initializes forwarding state
//! - `io.c:read_line()` (RL_CONVERT branch) - reader-side iconv
//! - `compat.c:837-842` - `filesfrom_convert` gating (`protect_args && files_from`)
//! - `flist.c:send_file_list()` - sender reads filenames from `filesfrom_fd`
//! - `options.c:server_options()` - sends `--files-from` args to server

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::Arc;

use crate::iconv::FilenameConverter;

/// Reads filenames from a local source and writes them to a socket/writer
/// as NUL-separated entries, matching upstream rsync's wire format.
///
/// If `eol_nulls` is true, the input is already NUL-delimited (from `--from0`).
/// Otherwise, CR and LF characters are converted to NUL bytes. Multiple
/// consecutive NUL bytes are collapsed. The stream is terminated with a
/// double-NUL sentinel.
///
/// When `iconv` is `Some`, each NUL-separated entry is transcoded with
/// [`FilenameConverter::local_to_remote`] before being written to the wire,
/// mirroring upstream `forward_filesfrom_data`'s `iconvbufs(ic_send, ...)`
/// call. When `iconv` is `None`, bytes are forwarded verbatim - equivalent
/// to upstream's `ic_send == (iconv_t)-1` case.
///
/// # Upstream Reference
///
/// - `io.c:forward_filesfrom_data()` - the core forwarding loop
/// - `compat.c:837-842` - `filesfrom_convert` gating predicate
pub fn forward_files_from<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    eol_nulls: bool,
    iconv: Option<&FilenameConverter>,
) -> io::Result<()> {
    let mut buf = vec![0u8; 4096];
    let mut current_entry: Vec<u8> = Vec::new();

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }

        let chunk = &mut buf[..n];

        // upstream: io.c:501-508 - transform CR and/or LF into '\0'.
        if !eol_nulls {
            for byte in chunk.iter_mut() {
                if *byte == b'\n' || *byte == b'\r' {
                    *byte = b'\0';
                }
            }
        }

        for &byte in chunk.iter() {
            if byte == b'\0' {
                if !current_entry.is_empty() {
                    write_filesfrom_entry(writer, &current_entry, iconv)?;
                    current_entry.clear();
                }
                // upstream: io.c:510-575 - collapse runs of consecutive '\0'.
            } else {
                current_entry.push(byte);
            }
        }
    }

    // Flush a trailing entry that lacks a terminating NUL.
    if !current_entry.is_empty() {
        write_filesfrom_entry(writer, &current_entry, iconv)?;
    }

    // upstream: io.c:484 - `write_buf(iobuf.out_fd, "\0\0", ff_lastchar ? 2 : 1)`.
    // Every entry above ends in its own NUL and `ff_lastchar` starts as NUL
    // (io.c:138), so one byte ends the list, an empty one too.
    writer.write_all(b"\0")?;
    writer.flush()?;

    Ok(())
}

/// A `--files-from` list that is open and has not been read.
///
/// The list can be a pipe, which gives its names once, so it is the open file
/// that is handed on and not its name.
///
/// upstream: options.c opens the list while it parses the options and keeps the
/// descriptor in `filesfrom_fd`.
#[derive(Clone, Debug)]
pub struct FilesFromFile(Arc<File>);

impl FilesFromFile {
    /// Takes over the open list.
    #[must_use]
    pub fn new(file: File) -> Self {
        Self(Arc::new(file))
    }
}

impl Read for FilesFromFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl PartialEq for FilesFromFile {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for FilesFromFile {}

/// This process's standard input, for reading a `--files-from` list.
///
/// [`io::Stdin`] takes a descriptor that cannot be read (`EBADF`) for the end of
/// the input, and such a list would look empty.
///
/// # Errors
///
/// Fails when the descriptor cannot be duplicated.
pub fn files_from_stdin() -> io::Result<impl Read> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let list = io::stdin().as_fd().try_clone_to_owned()?;
        Ok(File::from(list))
    }
    #[cfg(not(unix))]
    {
        Ok(io::stdin())
    }
}

/// Writes a single `--files-from` entry, applying iconv when configured.
fn write_filesfrom_entry<W: Write>(
    writer: &mut W,
    entry: &[u8],
    iconv: Option<&FilenameConverter>,
) -> io::Result<()> {
    // upstream: io.c:524 - ICB_INCLUDE_BAD converts what it can and copies
    // each unconvertible byte through verbatim (rsync.c:267).
    let bytes: Cow<'_, [u8]> = match iconv {
        Some(converter) => converter.local_to_remote_lossy(entry).output,
        None => Cow::Borrowed(entry),
    };
    writer.write_all(&bytes)?;
    writer.write_all(b"\0")?;
    Ok(())
}

/// Reads NUL-separated filenames from a remote source (wire protocol).
///
/// Returns each filename as a raw byte vector. The stream is terminated by a
/// double-NUL sentinel (an empty filename after a NUL). Empty entries between
/// NULs are skipped.
///
/// Names are carried as raw bytes, never UTF-8-validated, mirroring upstream
/// rsync which handles filenames as `char*` byte strings. A non-UTF-8 name
/// (a legal filename on Unix) therefore round-trips intact instead of being
/// silently dropped.
///
/// When `iconv` is `Some`, each NUL-separated entry is transcoded with
/// [`FilenameConverter::remote_to_local`], mirroring upstream
/// `read_line(RL_CONVERT)`'s `iconvbufs(ic_recv, ...)` call. When `iconv` is
/// `None`, wire bytes are forwarded verbatim - equivalent to upstream's
/// `ic_recv == (iconv_t)-1` case.
///
/// This is used by the sender process to receive the file list from the
/// client when `--files-from=-` was passed (stdin/socket forwarding).
///
/// # Upstream Reference
///
/// - `flist.c:2897` - `read_line(filesfrom_fd, fbuf, sizeof fbuf, rl_flags)`
///   with `RL_EOL_NULLS` set when `reading_remotely`
/// - `io.c:read_line()` (RL_CONVERT branch) - `iconvbufs(ic_recv, ...)`
/// - `compat.c:837-842` - `filesfrom_convert` gating predicate
pub fn read_files_from_stream<R: Read>(
    reader: &mut R,
    iconv: Option<&FilenameConverter>,
) -> io::Result<Vec<Vec<u8>>> {
    read_files_from_stream_inner(reader, iconv, None)
}

/// Default defensive deadline for the receiver-side files-from loop.
///
/// Upstream `io.c:forward_filesfrom_data` blocks indefinitely on the wire
/// because the kernel buffers between the two halves of the loop. When a
/// PULL client fails to stage the bytes (as in the UTS-V3.D `files-from`
/// 4th-invocation hang), the remote sender's `recv_filesfrom` loop would
/// otherwise hang the full 300 s test ceiling. 30 s is high enough to
/// tolerate large file lists over slow links yet low enough to surface a
/// resolver regression as a typed `ETIMEDOUT` (exit code 30) rather than a
/// silent stall.
pub const FILES_FROM_RECV_DEFAULT_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(30);

/// Reads NUL-separated filenames with a defensive total-elapsed deadline.
///
/// Behaves like [`read_files_from_stream`] but returns
/// `io::ErrorKind::TimedOut` if the cumulative wall-clock time spent
/// blocked on `reader.read` exceeds `deadline`. The deadline is checked
/// before each per-byte read; in-flight reads are not interrupted.
///
/// This is the receiver-side defensive timeout specified by the
/// UTS-V3.D audit at `docs/design/uts-v3-d-files-from-hang-audit.md`. It
/// turns a 300 s testsuite hang into a clean `ETIMEDOUT` exit.
pub fn read_files_from_stream_with_deadline<R: Read>(
    reader: &mut R,
    iconv: Option<&FilenameConverter>,
    deadline: std::time::Duration,
) -> io::Result<Vec<Vec<u8>>> {
    read_files_from_stream_inner(reader, iconv, Some(deadline))
}

fn read_files_from_stream_inner<R: Read>(
    reader: &mut R,
    iconv: Option<&FilenameConverter>,
    deadline: Option<std::time::Duration>,
) -> io::Result<Vec<Vec<u8>>> {
    let mut filenames = Vec::new();
    let mut current = Vec::new();
    let start = deadline.map(|_| std::time::Instant::now());

    let mut byte_buf = [0u8; 1];
    loop {
        if let (Some(start), Some(deadline)) = (start, deadline)
            && start.elapsed() >= deadline
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "--files-from stream read exceeded {} s deadline",
                    deadline.as_secs()
                ),
            ));
        }
        let n = reader.read(&mut byte_buf)?;
        if n == 0 {
            // Unexpected EOF - flush any pending entry then return.
            if !current.is_empty() {
                push_decoded_filename(&mut filenames, &current, iconv);
                current.clear();
            }
            break;
        }

        let byte = byte_buf[0];
        if byte == b'\0' {
            if current.is_empty() {
                // Double-NUL: end of stream.
                break;
            }
            push_decoded_filename(&mut filenames, &current, iconv);
            current.clear();
        } else {
            current.push(byte);
        }
    }

    Ok(filenames)
}

/// Pushes a single wire entry as raw bytes, applying iconv when configured.
///
/// The name is kept as raw bytes and never UTF-8-validated, so a non-UTF-8
/// filename (legal on Unix) is preserved verbatim rather than silently
/// dropped. Empty entries are skipped, matching the double-NUL / collapsed-run
/// handling upstream applies to filenames.
fn push_decoded_filename(out: &mut Vec<Vec<u8>>, raw: &[u8], iconv: Option<&FilenameConverter>) {
    // upstream: io.c:1563 - read_line(RL_CONVERT) uses ICB_INCLUDE_BAD, which
    // converts what it can and copies each unconvertible byte through
    // verbatim (rsync.c:267).
    let bytes: Cow<'_, [u8]> = match iconv {
        Some(converter) => converter.remote_to_local_lossy(raw).output,
        None => Cow::Borrowed(raw),
    };
    if !bytes.is_empty() {
        out.push(bytes.into_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn forward_newline_delimited_file() {
        let input = b"file1.txt\nfile2.txt\nfile3.txt\n";
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();

        forward_files_from(&mut reader, &mut output, false, None).unwrap();

        assert_eq!(output, b"file1.txt\0file2.txt\0file3.txt\0\0");
    }

    #[test]
    fn forward_null_delimited_file() {
        let input = b"file1.txt\0file2.txt\0file3.txt\0";
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();

        forward_files_from(&mut reader, &mut output, true, None).unwrap();

        assert_eq!(output, b"file1.txt\0file2.txt\0file3.txt\0\0");
    }

    #[test]
    fn forward_crlf_endings() {
        let input = b"file1.txt\r\nfile2.txt\r\n";
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();

        forward_files_from(&mut reader, &mut output, false, None).unwrap();

        assert_eq!(output, b"file1.txt\0file2.txt\0\0");
    }

    #[test]
    fn forward_no_trailing_newline() {
        let input = b"file1.txt\nfile2.txt";
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();

        forward_files_from(&mut reader, &mut output, false, None).unwrap();

        assert_eq!(output, b"file1.txt\0file2.txt\0\0");
    }

    /// A second NUL would be read as the start of the next message.
    ///
    /// upstream: io.c:484 with `ff_lastchar` still NUL (io.c:138).
    #[test]
    fn forward_empty_input() {
        let input = b"";
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();

        forward_files_from(&mut reader, &mut output, false, None).unwrap();

        assert_eq!(output, b"\0");
    }

    #[test]
    fn forward_only_blank_lines() {
        for (input, eol_nulls) in [(&b"\n\r\n\n"[..], false), (&b"\0\0"[..], true)] {
            let mut output = Vec::new();

            forward_files_from(&mut Cursor::new(input), &mut output, eol_nulls, None).unwrap();

            assert_eq!(output, b"\0", "{input:?}");
        }
    }

    #[test]
    fn forward_single_file() {
        let input = b"only.txt\n";
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();

        forward_files_from(&mut reader, &mut output, false, None).unwrap();

        assert_eq!(output, b"only.txt\0\0");
    }

    #[test]
    fn forward_blank_lines_collapsed() {
        let input = b"file1.txt\n\n\nfile2.txt\n";
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();

        forward_files_from(&mut reader, &mut output, false, None).unwrap();

        assert_eq!(output, b"file1.txt\0file2.txt\0\0");
    }

    #[test]
    fn read_nul_terminated_stream() {
        let input = b"file1.txt\0file2.txt\0file3.txt\0\0";
        let mut reader = Cursor::new(input);

        let files = read_files_from_stream(&mut reader, None).unwrap();

        assert_eq!(
            files,
            vec![
                b"file1.txt".to_vec(),
                b"file2.txt".to_vec(),
                b"file3.txt".to_vec()
            ]
        );
    }

    #[test]
    fn read_preserves_non_utf8_entry() {
        // A non-UTF-8 filename (0xFF byte) is a legal name on Unix. Upstream
        // carries filenames as raw char* bytes and never UTF-8-validates, so
        // the sender must receive the exact bytes rather than silently drop
        // the entry (which corrupts the file list and aborts the transfer).
        let input = b"foo\xffbar.txt\0plain.txt\0\0";
        let mut reader = Cursor::new(input);

        let files = read_files_from_stream(&mut reader, None).unwrap();

        assert_eq!(
            files,
            vec![b"foo\xffbar.txt".to_vec(), b"plain.txt".to_vec()]
        );
    }

    #[test]
    fn read_preserves_backslash_entry() {
        // A backslash is a literal filename byte on Unix, not an escape, and
        // must survive the wire read verbatim.
        let input = b"back\\slash.txt\0\0";
        let mut reader = Cursor::new(input);

        let files = read_files_from_stream(&mut reader, None).unwrap();

        assert_eq!(files, vec![b"back\\slash.txt".to_vec()]);
    }

    #[test]
    fn read_empty_stream() {
        let input = b"\0";
        let mut reader = Cursor::new(input);

        let files = read_files_from_stream(&mut reader, None).unwrap();

        assert!(files.is_empty());
    }

    #[test]
    fn read_single_file_stream() {
        let input = b"only.txt\0\0";
        let mut reader = Cursor::new(input);

        let files = read_files_from_stream(&mut reader, None).unwrap();

        assert_eq!(files, vec![b"only.txt".to_vec()]);
    }

    #[test]
    fn read_unexpected_eof() {
        let input = b"partial.txt";
        let mut reader = Cursor::new(input);

        let files = read_files_from_stream(&mut reader, None).unwrap();

        assert_eq!(files, vec![b"partial.txt".to_vec()]);
    }

    #[test]
    fn roundtrip_newline_delimited() {
        let input = b"alpha.txt\nbeta.txt\ngamma.txt\n";
        let mut reader = Cursor::new(input);
        let mut wire = Vec::new();

        forward_files_from(&mut reader, &mut wire, false, None).unwrap();

        let mut wire_reader = Cursor::new(&wire);
        let files = read_files_from_stream(&mut wire_reader, None).unwrap();

        assert_eq!(
            files,
            vec![
                b"alpha.txt".to_vec(),
                b"beta.txt".to_vec(),
                b"gamma.txt".to_vec()
            ]
        );
    }

    #[test]
    fn roundtrip_null_delimited() {
        let input = b"one.txt\0two.txt\0three.txt\0";
        let mut reader = Cursor::new(input);
        let mut wire = Vec::new();

        forward_files_from(&mut reader, &mut wire, true, None).unwrap();

        let mut wire_reader = Cursor::new(&wire);
        let files = read_files_from_stream(&mut wire_reader, None).unwrap();

        assert_eq!(
            files,
            vec![
                b"one.txt".to_vec(),
                b"two.txt".to_vec(),
                b"three.txt".to_vec()
            ]
        );
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn forward_with_identity_converter_matches_no_iconv() {
        let identity = FilenameConverter::new("UTF-8", "UTF-8").expect("converter");
        let input = b"alpha.txt\nbeta.txt\n";
        let mut wire_with = Vec::new();
        let mut wire_without = Vec::new();

        forward_files_from(
            &mut Cursor::new(input),
            &mut wire_with,
            false,
            Some(&identity),
        )
        .unwrap();
        forward_files_from(&mut Cursor::new(input), &mut wire_without, false, None).unwrap();

        assert_eq!(wire_with, wire_without);
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn forward_transcodes_each_entry_separately() {
        // Latin-1 local → UTF-8 wire. NUL delimiters must remain verbatim
        // and each entry is converted in isolation.
        let converter = FilenameConverter::new("ISO-8859-1", "UTF-8").expect("converter");
        // Latin-1 bytes for "café" (0xE9 = é) and "naïve" (0xEF = ï).
        let input: &[u8] = b"caf\xE9\nna\xEFve\n";
        let mut wire = Vec::new();

        forward_files_from(&mut Cursor::new(input), &mut wire, false, Some(&converter)).unwrap();

        // UTF-8 encoding: é = C3 A9, ï = C3 AF.
        assert_eq!(wire, b"caf\xC3\xA9\0na\xC3\xAFve\0\0");
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn read_transcodes_each_entry_separately() {
        // UTF-8 wire → Latin-1 local. Each entry is converted in isolation,
        // so NUL delimiters and the double-NUL terminator stay verbatim.
        // We verify the round-trip in the next test rather than reading
        // raw Latin-1 bytes through the String API (which requires UTF-8).
        let converter = FilenameConverter::new("UTF-8", "ISO-8859-1").expect("converter");
        // Wire bytes are Latin-1 (remote=ISO-8859-1) for "café" / "naïve".
        let wire: &[u8] = b"caf\xE9\0na\xEFve\0\0";

        let files = read_files_from_stream(&mut Cursor::new(wire), Some(&converter)).unwrap();

        assert_eq!(
            files,
            vec!["café".as_bytes().to_vec(), "naïve".as_bytes().to_vec()]
        );
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn roundtrip_with_iconv_latin1_local_utf8_wire() {
        // Local is Latin-1 (writer side uses local_to_remote = Latin-1 → UTF-8).
        // Reader side uses remote_to_local = UTF-8 → UTF-8 (no-op when local
        // matches wire), so we instead read with a UTF-8/UTF-8 identity to
        // observe the post-write wire bytes as a String.
        let writer_iconv = FilenameConverter::new("ISO-8859-1", "UTF-8").expect("writer converter");
        let reader_iconv = FilenameConverter::new("UTF-8", "UTF-8").expect("converter");

        let input: &[u8] = b"caf\xE9\nna\xEFve\n";
        let mut wire = Vec::new();
        forward_files_from(
            &mut Cursor::new(input),
            &mut wire,
            false,
            Some(&writer_iconv),
        )
        .unwrap();

        let files = read_files_from_stream(&mut Cursor::new(&wire), Some(&reader_iconv)).unwrap();
        assert_eq!(
            files,
            vec!["café".as_bytes().to_vec(), "naïve".as_bytes().to_vec()]
        );
    }

    /// A name holding one invalid byte must still have its valid characters
    /// converted, with only the bad byte copied through. Upstream's
    /// ICB_INCLUDE_BAD works byte by byte (rsync.c:267); keeping the whole
    /// name raw would make a sender look up the wire spelling of `é` and miss
    /// a file 3.5.2 finds.
    #[cfg(feature = "iconv")]
    #[test]
    fn read_converts_around_an_invalid_byte() {
        let converter = FilenameConverter::new("ISO-8859-1", "UTF-8").expect("converter");
        let wire: &[u8] = b"caf\xC3\xA9\xFF\0\0";

        let files = read_files_from_stream(&mut Cursor::new(wire), Some(&converter)).unwrap();

        assert_eq!(files, vec![b"caf\xE9\xFF".to_vec()]);
    }

    /// The forwarding side mirrors io.c:524: convert what converts, copy the
    /// invalid byte, never substitute U+FFFD and never keep the whole name raw.
    #[cfg(feature = "iconv")]
    #[test]
    fn forward_converts_around_an_invalid_byte() {
        let converter = FilenameConverter::new("UTF-8", "ISO-8859-1").expect("converter");
        let input: &[u8] = b"caf\xC3\xA9\xFF\n";
        let mut wire = Vec::new();

        forward_files_from(&mut Cursor::new(input), &mut wire, false, Some(&converter)).unwrap();

        assert_eq!(wire, b"caf\xE9\xFF\0\0");
    }
}
