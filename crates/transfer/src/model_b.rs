//! Measurement prototype: I/O model B, a generator thread and a receiver
//! thread on the receiving side, as upstream's two processes.
//!
//! Selected by `OC_RSYNC_TEST_IO_MODEL=b`, read once per process. Unset, no
//! code in this module runs.
//!
//! upstream: main.c:1078 do_recv() forks; the generator process writes the
//! socket (generator.c:2260 generate_files()), the receiver process reads it
//! (receiver.c:736 recv_files()), and what the receiver must send goes to the
//! generator over the error pipe (io.c:1104 send_msg()), which forwards it.
//! Here the pipe is an in-process queue of [`WireOp`].

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use protocol::ProtocolVersion;

use crate::writer::{MessageRoute, MsgInfoSender, ServerWriter};

/// Whether model B was selected for this process.
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("OC_RSYNC_TEST_IO_MODEL").is_some_and(|v| v.eq_ignore_ascii_case("b"))
    })
}

/// A second handle on the connection's output, usable from another thread.
pub type WireSink = Box<dyn Write + Send>;

/// What the generator thread needs to frame output exactly as the session's
/// own writer does.
#[derive(Clone)]
pub(crate) struct WireConfig {
    pub(crate) sink: Arc<Mutex<WireSink>>,
    /// `stats.total_written` (upstream: io.c:977).
    pub(crate) written: Arc<AtomicU64>,
    pub(crate) routing: Option<(MessageRoute, ProtocolVersion)>,
    pub(crate) allowed_lull: Option<Duration>,
}

/// The raw descriptor as the generator thread writes it: blocking, counted.
pub(crate) struct CountedSink {
    sink: Arc<Mutex<WireSink>>,
    written: Arc<AtomicU64>,
}

impl Write for CountedSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self
            .sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(buf)?;
        self.written.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flush()
    }
}

impl std::fmt::Debug for WireConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireConfig").finish_non_exhaustive()
    }
}

impl WireConfig {
    /// The generator thread's multiplexed writer over the shared descriptor.
    pub(crate) fn open(&self) -> io::Result<ServerWriter<CountedSink>> {
        let mut wire = ServerWriter::new_plain(CountedSink {
            sink: Arc::clone(&self.sink),
            written: Arc::clone(&self.written),
        })
        .activate_multiplex()?;
        if let Some((route, protocol)) = self.routing {
            wire.set_message_routing(route, protocol);
        }
        wire.set_allowed_lull(self.allowed_lull);
        Ok(wire)
    }
}

/// One thing to put on the wire, in the order it was produced.
pub(crate) enum WireOp {
    Data(Vec<u8>),
    Info(Vec<u8>),
    ErrorXfer(Vec<u8>),
    Error(Vec<u8>),
    Warning(Vec<u8>),
    Deleted(Vec<u8>),
    Success(i32),
    BlockStats(u64),
    Keepalive,
    Flush,
}

/// Collects output without touching the wire. The receiver thread's writer,
/// and the generator thread's writer while it holds shared state.
#[derive(Default)]
pub(crate) struct OpWriter {
    pub(crate) ops: Vec<WireOp>,
}

impl OpWriter {
    /// Writes every collected op to `wire`, in order.
    pub(crate) fn replay<W: Write>(&mut self, wire: &mut ServerWriter<W>) -> io::Result<()> {
        replay(std::mem::take(&mut self.ops), wire)
    }
}

/// Writes `ops` to `wire`, in order.
pub(crate) fn replay<W: Write>(ops: Vec<WireOp>, wire: &mut ServerWriter<W>) -> io::Result<()> {
    for op in ops {
        match op {
            WireOp::Data(bytes) => wire.write_all(&bytes)?,
            WireOp::Info(bytes) => wire.send_msg_info(&bytes)?,
            WireOp::ErrorXfer(bytes) => wire.send_msg_error_xfer(&bytes)?,
            WireOp::Error(bytes) => wire.send_msg_error(&bytes)?,
            WireOp::Warning(bytes) => wire.send_msg_warning(&bytes)?,
            WireOp::Deleted(bytes) => wire.send_msg_deleted(&bytes)?,
            WireOp::Success(ndx) => wire.send_msg_success(ndx)?,
            WireOp::BlockStats(count) => wire.send_msg_block_stats(count)?,
            WireOp::Keepalive => {
                MsgInfoSender::maybe_send_keepalive(wire)?;
            }
            WireOp::Flush => wire.flush()?,
        }
    }
    Ok(())
}

impl Write for OpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.ops.last_mut() {
            Some(WireOp::Data(bytes)) => bytes.extend_from_slice(buf),
            _ => self.ops.push(WireOp::Data(buf.to_vec())),
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !matches!(self.ops.last(), Some(WireOp::Flush) | None) {
            self.ops.push(WireOp::Flush);
        }
        Ok(())
    }
}

impl MsgInfoSender for OpWriter {
    fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
        self.ops.push(WireOp::Info(data.to_vec()));
        Ok(())
    }

    fn send_msg_error_xfer(&mut self, data: &[u8]) -> io::Result<()> {
        self.ops.push(WireOp::ErrorXfer(data.to_vec()));
        Ok(())
    }

    fn send_msg_error(&mut self, data: &[u8]) -> io::Result<()> {
        self.ops.push(WireOp::Error(data.to_vec()));
        Ok(())
    }

    fn send_msg_warning(&mut self, data: &[u8]) -> io::Result<()> {
        self.ops.push(WireOp::Warning(data.to_vec()));
        Ok(())
    }

    fn send_msg_deleted(&mut self, data: &[u8]) -> io::Result<()> {
        self.ops.push(WireOp::Deleted(data.to_vec()));
        Ok(())
    }

    fn send_msg_success(&mut self, ndx: i32) -> io::Result<()> {
        self.ops.push(WireOp::Success(ndx));
        Ok(())
    }

    fn send_msg_block_stats(&mut self, touched_blocks_4k: u64) -> io::Result<()> {
        self.ops.push(WireOp::BlockStats(touched_blocks_4k));
        Ok(())
    }

    fn maybe_send_keepalive(&mut self) -> io::Result<bool> {
        self.ops.push(WireOp::Keepalive);
        Ok(false)
    }

    fn is_output_multiplexed(&self) -> bool {
        true
    }
}

/// Takes `lock` for the generator thread. When the receiver thread holds it,
/// `wire` is written out first - the receiver may be waiting for a reply to a
/// request still buffered here - and `wanted` asks it to hand the lock over.
pub(crate) fn lock_for_generator<'m, T, W: Write>(
    lock: &'m Mutex<T>,
    wanted: &std::sync::atomic::AtomicBool,
    wire: &mut W,
) -> io::Result<std::sync::MutexGuard<'m, T>> {
    use std::sync::TryLockError;
    match lock.try_lock() {
        Ok(guard) => Ok(guard),
        Err(TryLockError::Poisoned(poisoned)) => Ok(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => {
            wire.flush()?;
            wanted.store(true, Ordering::Release);
            let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            wanted.store(false, Ordering::Release);
            Ok(guard)
        }
    }
}
