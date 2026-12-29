//! Error type for merge file operations.
//!
//! [`MergeFileError`] covers both I/O failures (file not found, permission
//! denied) and parse errors (unrecognised syntax, depth limit exceeded).

use std::io;
use std::path::Path;

use crate::PerDirMergeStop;

/// Error produced when a merge file cannot be read or contains invalid syntax.
///
/// The error carries the source file path and, when available, the 1-indexed
/// line number where the problem was detected.  The [`Display`](std::fmt::Display)
/// implementation formats this as `path:line: message` (or `path: message` when
/// no line number applies).
#[derive(Debug)]
pub struct MergeFileError {
    /// The file path that caused the error.
    pub path: String,
    /// The line number (1-indexed) if applicable.
    pub line: Option<usize>,
    /// Human-readable description of the error.
    pub message: String,
    /// Carries the [`PerDirMergeStop`] when a file that a rule stands for could
    /// not be read, which ends the run.
    pub(crate) stop: Option<io::Error>,
}

impl std::fmt::Display for MergeFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{}: {}", self.path, line, self.message),
            None => write!(f, "{}: {}", self.path, self.message),
        }
    }
}

impl std::error::Error for MergeFileError {}

impl MergeFileError {
    /// Creates an error from a file I/O failure.
    pub(crate) fn io_error(path: &Path, error: &io::Error) -> Self {
        Self {
            path: path.display().to_string(),
            line: None,
            message: error.to_string(),
            stop: None,
        }
    }

    /// Creates an error from the failed read of a file that a rule in the file
    /// at `path` stands for.
    pub(crate) fn stopped(path: &Path, stop: PerDirMergeStop) -> Self {
        Self {
            path: path.display().to_string(),
            line: None,
            message: stop.to_string(),
            stop: Some(io::Error::other(stop)),
        }
    }

    /// Creates an error from a parse failure at a specific line.
    pub(crate) fn parse_error(path: &Path, line: usize, message: impl Into<String>) -> Self {
        Self {
            path: path.display().to_string(),
            line: Some(line),
            message: message.into(),
            stop: None,
        }
    }
}
