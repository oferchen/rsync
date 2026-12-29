//! The embedded SSH connection as the transfer uses it.

use std::io;
use std::time::Duration;

use fast_io::transport::{Readiness, Transport};

use super::connect::{ChannelReader, ChannelWriter};

/// Both directions of an embedded SSH connection.
///
/// Neither a read nor a write waits; [`Transport::wait`] waits for both at once and
/// for a limited time. So the transfer goes on reading while its output has no
/// room, and applies `--timeout` with one clock for both directions.
///
/// upstream: io.c `perform_io()`, `check_timeout()`
pub struct ChannelTransport<'a> {
    reader: &'a mut ChannelReader,
    writer: &'a mut ChannelWriter,
}

impl<'a> ChannelTransport<'a> {
    /// The connection of `reader` and `writer`, which must belong together.
    pub const fn new(reader: &'a mut ChannelReader, writer: &'a mut ChannelWriter) -> Self {
        Self { reader, writer }
    }
}

impl Transport for ChannelTransport<'_> {
    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        Ok(self.reader.try_read(buf))
    }

    fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
        self.writer.try_write(buf)
    }

    fn wait(
        &mut self,
        input: bool,
        output: bool,
        timeout: Option<Duration>,
    ) -> io::Result<Readiness> {
        let writer = &*self.writer;
        let readable = self
            .reader
            .wait(input, || output && writer.has_room(), timeout)?;
        Ok(Readiness {
            readable,
            writable: output && writer.has_room(),
        })
    }
}
