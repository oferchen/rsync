//! Stub IOCP writer factory and policy-aware constructor.
//!
//! Mirrors the public surface of [`crate::iocp::file_factory`] so cross-platform
//! callers can name [`IocpWriterFactory`] and [`IocpOrStdWriter`] without
//! `#[cfg]` branching. On this platform the factory always falls back to
//! standard buffered I/O and [`writer_from_file`] rejects
//! [`crate::IocpPolicy::Enabled`] with [`io::ErrorKind::Unsupported`].

use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

use crate::traits::{FileWriter, FileWriterFactory, StdFileWriter};

use super::{IocpConfig, IocpWriter};

/// Factory that creates IOCP writers (always falls back to standard I/O).
#[derive(Debug, Clone, Default)]
pub struct IocpWriterFactory {
    config: IocpConfig,
    force_fallback: bool,
}

impl IocpWriterFactory {
    /// Creates a factory with custom configuration.
    #[must_use]
    pub fn with_config(config: IocpConfig) -> Self {
        Self {
            config,
            force_fallback: false,
        }
    }

    /// Forces fallback to standard I/O (no-op on this platform, always falls back).
    #[must_use]
    pub fn force_fallback(mut self, force: bool) -> Self {
        self.force_fallback = force;
        self
    }

    /// Returns whether IOCP will be used (always `false`).
    #[must_use]
    pub fn will_use_iocp(&self) -> bool {
        false
    }
}

/// Writer that can be either IOCP-based or standard I/O.
///
/// On this platform, always uses standard I/O.
pub enum IocpOrStdWriter {
    /// IOCP-based writer (never constructed on this platform).
    Iocp(IocpWriter),
    /// Standard buffered writer.
    Std(StdFileWriter),
}

impl std::fmt::Debug for IocpOrStdWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Iocp(_) => f.debug_tuple("Iocp").field(&"<iocp>").finish(),
            Self::Std(_) => f.debug_tuple("Std").field(&"<buffered>").finish(),
        }
    }
}

impl Write for IocpOrStdWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Iocp(w) => w.write(buf),
            Self::Std(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Iocp(w) => w.flush(),
            Self::Std(w) => w.flush(),
        }
    }
}

impl Seek for IocpOrStdWriter {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Iocp(w) => w.seek(pos),
            Self::Std(w) => w.seek(pos),
        }
    }
}

impl FileWriter for IocpOrStdWriter {
    fn bytes_written(&self) -> u64 {
        match self {
            Self::Iocp(w) => w.bytes_written(),
            Self::Std(w) => w.bytes_written(),
        }
    }

    fn sync(&mut self) -> io::Result<()> {
        match self {
            Self::Iocp(w) => w.sync(),
            Self::Std(w) => w.sync(),
        }
    }

    fn preallocate(&mut self, size: u64) -> io::Result<()> {
        match self {
            Self::Iocp(w) => w.preallocate(size),
            Self::Std(w) => w.preallocate(size),
        }
    }
}

impl FileWriterFactory for IocpWriterFactory {
    type Writer = IocpOrStdWriter;

    fn create(&self, path: &Path) -> io::Result<Self::Writer> {
        Ok(IocpOrStdWriter::Std(StdFileWriter::create(path)?))
    }

    fn create_with_size(&self, path: &Path, size: u64) -> io::Result<Self::Writer> {
        Ok(IocpOrStdWriter::Std(StdFileWriter::create_with_size(
            path, size,
        )?))
    }
}

/// Creates a writer from an existing file handle, respecting the IOCP policy.
///
/// On non-Windows platforms, `Enabled` returns an error since IOCP is unavailable.
/// `Auto` and `Disabled` both use standard buffered I/O.
///
/// # Errors
///
/// Returns `io::ErrorKind::Unsupported` when the policy is `Enabled`.
pub fn writer_from_file(
    file: std::fs::File,
    buffer_capacity: usize,
    policy: crate::IocpPolicy,
) -> io::Result<IocpOrStdWriter> {
    if matches!(policy, crate::IocpPolicy::Enabled) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "IOCP requested but not available on this platform",
        ));
    }
    Ok(IocpOrStdWriter::Std(
        StdFileWriter::from_file_with_capacity(file, buffer_capacity),
    ))
}
