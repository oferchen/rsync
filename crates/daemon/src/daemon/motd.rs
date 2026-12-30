//! The message of the day, sent to every client right after the greeting.
//!
//! # Upstream Reference
//!
//! - `clientserver.c` `exchange_protocols()`

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use super::operator_file;

/// Bytes taken from the file with one read, as many as upstream's `line` holds.
const CHUNK: usize = 5120;

/// What the daemon greets a client with.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Motd {
    /// The config's `motd file`, read for each connection.
    file: Option<PathBuf>,
    /// The text of the command line, which has no counterpart in rsync.
    text: Vec<u8>,
}

/// Why a message could not be sent.
#[derive(Debug)]
pub(crate) enum MotdError {
    /// The file opened and could not be read.
    Read {
        /// The value of `motd file`.
        path: PathBuf,
        /// The error of the read.
        error: io::Error,
    },
    /// The client does not take the message.
    Send(io::Error),
}

impl Motd {
    /// Names the `motd file` of the config; `None` when it has none.
    pub(crate) fn set_file(&mut self, file: Option<PathBuf>) {
        self.file = file;
    }

    /// Adds the content of the file named by `--motd-file`, read at once.
    pub(crate) fn append_file(&mut self, path: &Path) -> io::Result<()> {
        operator_file::open_read(path)?.read_to_end(&mut self.text)?;
        if self.text.last().is_some_and(|&last| last != b'\n') {
            self.text.push(b'\n');
        }
        Ok(())
    }

    /// Adds the line given with `--motd-line`.
    pub(crate) fn append_line(&mut self, line: &str) {
        self.text.extend_from_slice(line.as_bytes());
        self.text.push(b'\n');
    }

    /// Passes the message to `send`, byte for byte, and ends it with a newline.
    ///
    /// A file that does not open is left out. One that opens and cannot be read
    /// is an error, on which the daemon ends the connection.
    ///
    /// upstream: clientserver.c `exchange_protocols()`
    pub(crate) fn send(
        &self,
        mut send: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), MotdError> {
        if self.file.is_none() && self.text.is_empty() {
            return Ok(());
        }
        if let Some(path) = &self.file
            && let Ok(file) = operator_file::open_read(path)
        {
            send_file(file, path, &mut send)?;
        }
        if !self.text.is_empty() {
            send(&self.text).map_err(MotdError::Send)?;
        }
        send(b"\n").map_err(MotdError::Send)
    }
}

fn send_file(
    mut file: File,
    path: &Path,
    send: &mut impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<(), MotdError> {
    let mut chunk = [0u8; CHUNK];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(len) => send(&chunk[..len]).map_err(MotdError::Send)?,
            // upstream: clientserver.c `fread_retry()`
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(MotdError::Read {
                    path: path.to_path_buf(),
                    error,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(motd: &Motd) -> Vec<u8> {
        let mut out = Vec::new();
        motd.send(|bytes| {
            out.extend_from_slice(bytes);
            Ok(())
        })
        .expect("send the message");
        out
    }

    fn motd_of(path: PathBuf) -> Motd {
        let mut motd = Motd::default();
        motd.set_file(Some(path));
        motd
    }

    /// A client of a daemon without a message must not see an empty line.
    #[test]
    fn nothing_is_sent_without_a_message() {
        assert!(sent(&Motd::default()).is_empty());
    }

    /// rsync copies the bytes of the file: no charset, no line ends changed, no
    /// newline added but the one that ends the message.
    #[test]
    fn the_file_is_sent_byte_for_byte() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("motd");
        let content = b"Bienvenue \xe9\r\nlast line without an end";
        std::fs::write(&path, content).expect("write motd");

        assert_eq!(sent(&motd_of(path)), [content.as_slice(), b"\n"].concat());
    }

    /// The administrator may change the message while the daemon runs.
    #[test]
    fn a_changed_file_is_sent_to_the_next_client() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("motd");
        let motd = motd_of(path.clone());

        std::fs::write(&path, "one\n").expect("write motd");
        assert_eq!(sent(&motd), b"one\n\n");
        std::fs::write(&path, "two\n").expect("change motd");
        assert_eq!(sent(&motd), b"two\n\n");
    }

    /// A message longer than one read arrives whole.
    #[test]
    fn a_long_file_is_sent_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("motd");
        let content: Vec<u8> = (0..=u8::MAX).cycle().take(CHUNK * 2 + 7).collect();
        std::fs::write(&path, &content).expect("write motd");

        assert_eq!(
            sent(&motd_of(path)),
            [content.as_slice(), b"\n".as_slice()].concat()
        );
    }

    /// A missing file is no error; the newline is sent all the same.
    #[test]
    fn a_missing_file_leaves_only_the_newline() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(sent(&motd_of(dir.path().join("missing"))), b"\n");
    }

    /// The text of the command line follows the config's file.
    #[test]
    fn the_command_line_text_follows_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("motd");
        std::fs::write(&path, "file\n").expect("write motd");
        let extra = dir.path().join("extra");
        std::fs::write(&extra, "extra without an end").expect("write extra");

        let mut motd = motd_of(path);
        motd.append_file(&extra).expect("read extra");
        motd.append_line("line");
        assert_eq!(sent(&motd), b"file\nextra without an end\nline\n\n");
    }

    /// A directory opens and cannot be read. The message must not pass for
    /// complete: rsync logs the error and ends the connection.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut out = Vec::new();
        let outcome = motd_of(dir.path().to_path_buf()).send(|bytes| {
            out.extend_from_slice(bytes);
            Ok(())
        });

        match outcome {
            Err(MotdError::Read { path, error }) => {
                assert_eq!(path, dir.path());
                assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
            }
            other => panic!("expected a read error, got {other:?}"),
        }
        assert!(out.is_empty(), "nothing may follow the failed read");
    }
}
