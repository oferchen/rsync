//! Trait for sending `MSG_INFO` protocol messages through multiplexed streams.
//!
//! Allows the receiver to emit itemize output as `MSG_INFO` frames without
//! being tightly coupled to [`ServerWriter`]. Writers that support multiplexed
//! output implement this trait; writers that do not use the default no-op.

use std::io::{self, Write};

use protocol::MessageCode;

use super::counting::CountingWriter;
use super::multiplex::BatchRoute;
use super::server::ServerWriter;

/// Trait for writers that can send `MSG_INFO` multiplexed messages.
///
/// Writers that support multiplexed output (like `ServerWriter` and
/// [`CountingWriter`]) implement this trait to forward `MSG_INFO` payloads
/// through the multiplex layer; writers that do not support it use the
/// default no-op.
///
/// # Upstream Reference
///
/// - `log.c:624-635` - `rwrite()` sends FINFO/FCLIENT as `MSG_INFO` when `am_server`
pub trait MsgInfoSender {
    /// Sends a `MSG_INFO` frame through the multiplexed output stream.
    ///
    /// The default implementation is a no-op, suitable for writers that do
    /// not support multiplexed protocol messages (e.g., plain `Vec<u8>` in tests).
    fn send_msg_info(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// Sends a `MSG_ERROR_XFER` frame through the multiplexed output stream.
    ///
    /// Mirrors upstream `rsyserr(FERROR_XFER, ...)`: the peer's `rwrite()`
    /// sets `got_xfer_error = 1` on receipt, so the transfer terminates with
    /// `RERR_PARTIAL` (exit 23) rather than success. Used by the receiver to
    /// report per-file transfer errors (e.g. a failed output `mkstemp()`) that
    /// force the incoming delta to be discarded.
    ///
    /// The default implementation is a no-op, matching [`Self::send_msg_info`].
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:487` - `rsyserr(FERROR_XFER, errno, "mkstemp %s failed", ...)`
    /// - `log.c:607` - receipt of `FERROR_XFER` sets `got_xfer_error = 1`
    fn send_msg_error_xfer(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// Sends a `MSG_ERROR` frame through the multiplexed output stream.
    ///
    /// Mirrors upstream `rprintf(FERROR, ...)`: the text reaches the peer's
    /// stderr, but - unlike [`Self::send_msg_error_xfer`] - it leaves the peer's
    /// `got_xfer_error` clear, so on its own it never changes the exit code. Used
    /// for the follow-up notice a failed or refused directory prints before its
    /// contents are dropped.
    ///
    /// The default implementation is a no-op, matching [`Self::send_msg_info`].
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2320` - `rprintf(FERROR, "*** Skipping any contents from
    ///   this failed directory ***\n")`
    /// - `log.c:624-635` - `FERROR` maps to `MSG_ERROR` without touching
    ///   `got_xfer_error`
    fn send_msg_error(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// Sends a `MSG_WARNING` frame through the multiplexed output stream.
    ///
    /// Mirrors upstream `rprintf(FWARNING, ...)` from a server-side sender: the
    /// text reaches the client on the far end of a daemon or SSH connection. The
    /// writer applies the route and the pre-30 downgrade to `MSG_INFO`
    /// (`log.c:628-633`), so callers pass the warning as it is.
    ///
    /// The default implementation is a no-op, matching [`Self::send_msg_info`].
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:624-635` - `rwrite()` sends `MSG_WARNING` when `am_server`
    /// - `log.c:628-633` - `protocol_version < 30` maps `MSG_WARNING` to `MSG_INFO`
    fn send_msg_warning(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// Sends a `MSG_DELETED` frame carrying the raw name of a deleted entry.
    ///
    /// A server generator emits one frame per deletion so the client renders the
    /// `deleting <path>` line itself (the client owns the verbosity and itemize
    /// gating). Directories carry a trailing NUL in `data` so the peer can tell
    /// a directory from a regular file (upstream `log.c:1193-1194`).
    ///
    /// The default implementation is a no-op, matching [`Self::send_msg_info`].
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:1192-1200` - `am_server && protocol_version >= 29` sends
    ///   `send_msg(MSG_DELETED, fname, len, am_generator)`.
    fn send_msg_deleted(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// Sends a `MSG_SUCCESS` frame carrying the committed file's wire NDX.
    ///
    /// The receiver emits this once a file has been fully received and committed
    /// (`recv_ok == 1`), telling the sender it is now safe to unlink that file's
    /// `--remove-source-files` source. The payload is the bare 4-byte
    /// little-endian file index.
    ///
    /// The default implementation is a no-op, matching [`Self::send_msg_info`].
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1505-1509` - `send_msg_success(fname, ndx)` on `recv_ok == 1`.
    /// - `io.c:1280` `send_msg_success()` - `send_msg_int(MSG_SUCCESS, ndx)` wire framing.
    fn send_msg_success(&mut self, _ndx: i32) -> io::Result<()> {
        Ok(())
    }

    /// Sends a `MSG_BLOCK_STATS` frame carrying the receiver's count of
    /// distinct 4 KiB logical blocks written, as an 8-byte little-endian
    /// `int64`.
    ///
    /// Callers gate on protocol >= 33. The default implementation is a no-op,
    /// matching [`Self::send_msg_info`].
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1204-1209` - `SIVAL64(b, 0, stats.touched_blocks_4k);
    ///   send_msg(MSG_BLOCK_STATS, b, sizeof b, 0);`
    fn send_msg_block_stats(&mut self, _touched_blocks_4k: u64) -> io::Result<()> {
        Ok(())
    }

    /// Emits a lull keepalive if a `--timeout` is configured and the keepalive
    /// interval has elapsed with no output, returning `true` when an empty
    /// `MSG_DATA` frame was written.
    ///
    /// The generator/receiver calls this while it is busy with local disk work
    /// (the delete scan, the final directory-metadata retouch, and the per-file
    /// generate loop) so a remote sender does not trip its `--timeout` during a
    /// long silent stretch. The default implementation is a strict no-op,
    /// matching [`Self::send_msg_info`]; concrete multiplex writers override it
    /// to forward to the lull-gated emitter. It is a no-op unless `--timeout`
    /// is set (`allowed_lull` is `None`), so the default transfer path stays
    /// byte-for-byte identical.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:maybe_send_keepalive()` - the lull-gated empty-`MSG_DATA` emitter.
    /// - `generator.c:363` `delete_in_dir()`, `generator.c:3102`
    ///   `touch_up_dirs()`, `generator.c:3361` `generate_files()` - the
    ///   three generator sites that poke it during local disk work.
    fn maybe_send_keepalive(&mut self) -> io::Result<bool> {
        Ok(false)
    }

    /// [`Self::maybe_send_keepalive`] for a site that only keeps a long pass
    /// alive: it does nothing until the connection has written something, so
    /// the first poke is left to the generator's per-entry check
    /// (generator.c:3355-3364), which sees what the first entry buffered.
    fn maybe_send_keepalive_once_written(&mut self) -> io::Result<bool> {
        Ok(false)
    }

    /// Queues a keepalive after a read that waited for input, without
    /// flushing (io.c:997-1000 with no `MSK_ALLOW_FLUSH`).
    fn keepalive_after_read(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Lets at most `room` more bytes of messages reach the peer and keeps the
    /// rest in memory; `None` ends the limit. For a stretch in which this side
    /// reads nothing: a peer that is blocked on a full pipe of its own reads
    /// nothing either, so a longer write would never end.
    ///
    /// Ordinary data is not limited: the caller knows how much it has written.
    ///
    /// upstream: io.c - outside the sender, `send_msg()` doubles a full
    /// message buffer without a bound instead of waiting for room.
    fn limit_messages(&mut self, _room: Option<usize>) {}

    /// Whether messages are kept back because of [`Self::limit_messages`].
    fn keeps_messages_back(&self) -> bool {
        false
    }

    /// Bytes of messages and keepalives written since the last call.
    fn take_message_bytes(&mut self) -> usize {
        0
    }

    /// Bytes of queued messages that count neither as written nor as bound.
    fn unbound_message_bytes(&self) -> usize {
        0
    }

    /// The part of [`Self::unbound_message_bytes`] that [`Self::limit_messages`]
    /// lets out: whole messages, oldest first.
    fn ready_message_bytes(&self) -> usize {
        0
    }

    /// Whether a `MSG_SUCCESS` for a file below the wire index `ndx` is kept back.
    fn keeps_success_back(&self, _ndx: i32) -> bool {
        false
    }

    /// Makes the [`Self::ready_message_bytes`] leave ahead of the data written from
    /// now on, also when the limit is lowered. They count as written. Returns their
    /// bytes.
    ///
    /// upstream: io.c - perform_io() writes every queued message before
    /// `iobuf.out`.
    fn bind_messages(&mut self) -> usize {
        0
    }

    /// The allowed lull (`(timeout + 1) / 2`, io.c:1388), or `None` without
    /// `--timeout` or on a stream that is not multiplexed.
    fn keepalive_lull(&self) -> Option<std::time::Duration> {
        None
    }

    /// Selects where a batch-recorded stream lands: teed alongside the wire, or
    /// diverted into the batch instead of it.
    ///
    /// The sender flips to [`BatchRoute::Divert`] for the duration of a file's
    /// sum head + token stream under `--only-write-batch`, then back to
    /// [`BatchRoute::Tee`] so the NDX+attrs echo keeps reaching the receiver.
    /// The default implementation is a no-op, matching [`Self::send_msg_info`];
    /// writers with no batch recorder have nothing to route.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:557` - `int f_xfer = write_batch < 0 ? batch_fd : f_out;`
    fn set_batch_route(&mut self, _route: BatchRoute) {}

    /// Returns `true` when ordinary writes are wrapped in `MSG_DATA` multiplex
    /// frames (i.e. the output stream is multiplexed).
    ///
    /// The default is `false`, matching plain writers (e.g. test `Vec<u8>`
    /// sinks) that never frame their output. Callers forwarding `--files-from`
    /// names gate on this to reproduce upstream's `OUT_MULTIPLEXED` test.
    fn is_output_multiplexed(&self) -> bool {
        false
    }

    /// Writes forwarded `--files-from` names to the socket bypassing `MSG_DATA`
    /// framing, mirroring upstream's `MPLX_TO_BUFFERED` switch.
    ///
    /// Below protocol 31 a receiver forwards its local files-from names to the
    /// sender un-multiplexed. On a multiplexed stream that means flushing any
    /// pending frame, then writing the payload raw, leaving the stream
    /// multiplexed for subsequent output. Callers gate on
    /// [`is_output_multiplexed`](Self::is_output_multiplexed); the default is a
    /// no-op because plain writers never advertise multiplexing and instead
    /// take the caller's normal `write_all` path.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:1494-1504` `start_filesfrom_forwarding()` -
    ///   `io_end_multiplex_out(MPLX_TO_BUFFERED)`.
    fn write_files_from_unframed(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

impl<W: Write> MsgInfoSender for ServerWriter<W> {
    // upstream: log.c:626-635 - every diagnostic passes the one routing
    // decision in rwrite(); plain mode sends nothing.
    fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
        self.send_diagnostic(MessageCode::Info, data)
    }

    fn send_msg_error_xfer(&mut self, data: &[u8]) -> io::Result<()> {
        self.send_diagnostic(MessageCode::ErrorXfer, data)
    }

    fn send_msg_error(&mut self, data: &[u8]) -> io::Result<()> {
        self.send_diagnostic(MessageCode::Error, data)
    }

    fn send_msg_warning(&mut self, data: &[u8]) -> io::Result<()> {
        self.send_diagnostic(MessageCode::Warning, data)
    }

    fn send_msg_deleted(&mut self, data: &[u8]) -> io::Result<()> {
        // upstream: log.c:1192-1196 - the MSG_DELETED path only exists on a
        // multiplexed server stream; plain mode never reaches this branch.
        if self.is_multiplexed() {
            self.send_message(MessageCode::Deleted, data)
        } else {
            Ok(())
        }
    }

    fn send_msg_success(&mut self, ndx: i32) -> io::Result<()> {
        // upstream: receiver.c:1505-1509 - MSG_SUCCESS only rides the
        // multiplexed server stream back to the sender; plain mode (e.g. tests)
        // never reaches this branch.
        if self.is_multiplexed() {
            self.send_success(ndx)
        } else {
            Ok(())
        }
    }

    fn send_msg_block_stats(&mut self, touched_blocks_4k: u64) -> io::Result<()> {
        // upstream: main.c:1207 SIVAL64 - the count is an int64 on the wire;
        // the tracker saturates at INT64_MAX so the cast never wraps.
        if self.is_multiplexed() {
            let count = i64::try_from(touched_blocks_4k).unwrap_or(i64::MAX);
            self.send_message(MessageCode::BlockStats, &count.to_le_bytes())
        } else {
            Ok(())
        }
    }

    fn maybe_send_keepalive(&mut self) -> io::Result<bool> {
        // Delegate to the lull-gated emitter. Duplicating the tiny variant match
        // (rather than calling the inherent method of the same name) keeps the
        // call unambiguous with this trait method.
        match self {
            Self::Multiplex(mux) => mux.maybe_send_keepalive(),
            Self::Plain(_) | Self::Taken => Ok(false),
        }
    }

    fn maybe_send_keepalive_once_written(&mut self) -> io::Result<bool> {
        match self {
            Self::Multiplex(mux) => mux.maybe_send_keepalive_once_written(),
            Self::Plain(_) | Self::Taken => Ok(false),
        }
    }

    fn keepalive_after_read(&mut self) -> io::Result<()> {
        match self {
            Self::Multiplex(mux) => mux.shared_out().borrow_mut().keepalive_after_read(),
            Self::Plain(_) | Self::Taken => Ok(()),
        }
    }

    fn limit_messages(&mut self, room: Option<usize>) {
        if let Self::Multiplex(mux) = self {
            mux.shared_out().borrow_mut().limit_messages(room);
        }
    }

    fn keeps_messages_back(&self) -> bool {
        match self {
            Self::Multiplex(mux) => mux.shared_out().borrow().keeps_messages_back(),
            Self::Plain(_) | Self::Taken => false,
        }
    }

    fn take_message_bytes(&mut self) -> usize {
        match self {
            Self::Multiplex(mux) => mux.shared_out().borrow_mut().take_message_bytes(),
            Self::Plain(_) | Self::Taken => 0,
        }
    }

    fn unbound_message_bytes(&self) -> usize {
        match self {
            Self::Multiplex(mux) => mux.shared_out().borrow().unbound_message_bytes(),
            Self::Plain(_) | Self::Taken => 0,
        }
    }

    fn ready_message_bytes(&self) -> usize {
        match self {
            Self::Multiplex(mux) => mux.shared_out().borrow().ready_message_bytes(),
            Self::Plain(_) | Self::Taken => 0,
        }
    }

    fn keeps_success_back(&self, ndx: i32) -> bool {
        match self {
            Self::Multiplex(mux) => mux.shared_out().borrow().keeps_success_back(ndx),
            Self::Plain(_) | Self::Taken => false,
        }
    }

    fn bind_messages(&mut self) -> usize {
        match self {
            Self::Multiplex(mux) => mux.shared_out().borrow_mut().bind_messages(),
            Self::Plain(_) | Self::Taken => 0,
        }
    }

    fn keepalive_lull(&self) -> Option<std::time::Duration> {
        Self::allowed_lull(self)
    }

    fn set_batch_route(&mut self, route: BatchRoute) {
        // Duplicating the inherent method's name here keeps the call at the
        // sender unambiguous; the inherent method owns the variant match.
        Self::set_batch_route(self, route);
    }

    fn is_output_multiplexed(&self) -> bool {
        self.is_multiplexed()
    }

    fn write_files_from_unframed(&mut self, data: &[u8]) -> io::Result<()> {
        // upstream: io.c:1504 start_filesfrom_forwarding() switches the stream to
        // MPLX_TO_BUFFERED; write_raw flushes the pending frame and emits the
        // payload without MSG_DATA framing, leaving the stream multiplexed.
        self.write_raw(data)
    }
}

/// Unit tests drive the goodbye handshake into a bare byte buffer; with no
/// message channel every `MSG_*` frame is a no-op there, as on any plain writer.
#[cfg(test)]
impl MsgInfoSender for Vec<u8> {}

impl<T: MsgInfoSender + ?Sized> MsgInfoSender for &mut T {
    fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
        (**self).send_msg_info(data)
    }

    fn send_msg_error_xfer(&mut self, data: &[u8]) -> io::Result<()> {
        (**self).send_msg_error_xfer(data)
    }

    fn send_msg_error(&mut self, data: &[u8]) -> io::Result<()> {
        (**self).send_msg_error(data)
    }

    fn send_msg_warning(&mut self, data: &[u8]) -> io::Result<()> {
        (**self).send_msg_warning(data)
    }

    fn send_msg_deleted(&mut self, data: &[u8]) -> io::Result<()> {
        (**self).send_msg_deleted(data)
    }

    fn send_msg_success(&mut self, ndx: i32) -> io::Result<()> {
        (**self).send_msg_success(ndx)
    }

    fn send_msg_block_stats(&mut self, touched_blocks_4k: u64) -> io::Result<()> {
        (**self).send_msg_block_stats(touched_blocks_4k)
    }

    fn maybe_send_keepalive(&mut self) -> io::Result<bool> {
        (**self).maybe_send_keepalive()
    }

    fn maybe_send_keepalive_once_written(&mut self) -> io::Result<bool> {
        (**self).maybe_send_keepalive_once_written()
    }

    fn keepalive_after_read(&mut self) -> io::Result<()> {
        (**self).keepalive_after_read()
    }

    fn limit_messages(&mut self, room: Option<usize>) {
        (**self).limit_messages(room);
    }

    fn keeps_messages_back(&self) -> bool {
        (**self).keeps_messages_back()
    }

    fn take_message_bytes(&mut self) -> usize {
        (**self).take_message_bytes()
    }

    fn unbound_message_bytes(&self) -> usize {
        (**self).unbound_message_bytes()
    }

    fn ready_message_bytes(&self) -> usize {
        (**self).ready_message_bytes()
    }

    fn keeps_success_back(&self, ndx: i32) -> bool {
        (**self).keeps_success_back(ndx)
    }

    fn bind_messages(&mut self) -> usize {
        (**self).bind_messages()
    }

    fn keepalive_lull(&self) -> Option<std::time::Duration> {
        (**self).keepalive_lull()
    }

    fn set_batch_route(&mut self, route: BatchRoute) {
        (**self).set_batch_route(route);
    }

    fn is_output_multiplexed(&self) -> bool {
        (**self).is_output_multiplexed()
    }

    fn write_files_from_unframed(&mut self, data: &[u8]) -> io::Result<()> {
        (**self).write_files_from_unframed(data)
    }
}

impl<W: MsgInfoSender> MsgInfoSender for CountingWriter<W> {
    fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
        self.inner_ref_mut().send_msg_info(data)
    }

    fn send_msg_error_xfer(&mut self, data: &[u8]) -> io::Result<()> {
        self.inner_ref_mut().send_msg_error_xfer(data)
    }

    fn send_msg_error(&mut self, data: &[u8]) -> io::Result<()> {
        self.inner_ref_mut().send_msg_error(data)
    }

    fn send_msg_warning(&mut self, data: &[u8]) -> io::Result<()> {
        self.inner_ref_mut().send_msg_warning(data)
    }

    fn send_msg_deleted(&mut self, data: &[u8]) -> io::Result<()> {
        self.inner_ref_mut().send_msg_deleted(data)
    }

    fn send_msg_success(&mut self, ndx: i32) -> io::Result<()> {
        self.inner_ref_mut().send_msg_success(ndx)
    }

    fn send_msg_block_stats(&mut self, touched_blocks_4k: u64) -> io::Result<()> {
        self.inner_ref_mut().send_msg_block_stats(touched_blocks_4k)
    }

    fn maybe_send_keepalive(&mut self) -> io::Result<bool> {
        self.inner_ref_mut().maybe_send_keepalive()
    }

    fn maybe_send_keepalive_once_written(&mut self) -> io::Result<bool> {
        self.inner_ref_mut().maybe_send_keepalive_once_written()
    }

    fn keepalive_after_read(&mut self) -> io::Result<()> {
        self.inner_ref_mut().keepalive_after_read()
    }

    fn limit_messages(&mut self, room: Option<usize>) {
        self.inner_ref_mut().limit_messages(room);
    }

    fn keeps_messages_back(&self) -> bool {
        self.inner_ref().keeps_messages_back()
    }

    fn take_message_bytes(&mut self) -> usize {
        self.inner_ref_mut().take_message_bytes()
    }

    fn unbound_message_bytes(&self) -> usize {
        self.inner_ref().unbound_message_bytes()
    }

    fn ready_message_bytes(&self) -> usize {
        self.inner_ref().ready_message_bytes()
    }

    fn keeps_success_back(&self, ndx: i32) -> bool {
        self.inner_ref().keeps_success_back(ndx)
    }

    fn bind_messages(&mut self) -> usize {
        self.inner_ref_mut().bind_messages()
    }

    fn keepalive_lull(&self) -> Option<std::time::Duration> {
        self.inner_ref().keepalive_lull()
    }

    fn set_batch_route(&mut self, route: BatchRoute) {
        self.inner_ref_mut().set_batch_route(route);
    }

    fn is_output_multiplexed(&self) -> bool {
        self.inner_ref().is_output_multiplexed()
    }

    fn write_files_from_unframed(&mut self, data: &[u8]) -> io::Result<()> {
        self.inner_ref_mut().write_files_from_unframed(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WHY: the frame must be byte-identical to upstream's
    /// `SIVAL64(b, 0, n); send_msg(MSG_BLOCK_STATS, b, 8, 0)` - header tag
    /// `MPLEX_BASE + 11 = 18`, length 8, then the count as LE int64 - or a
    /// protocol-33 client rejects it as an invalid message.
    /// upstream: main.c:1204-1209, rsync.h:307.
    #[test]
    fn block_stats_frame_matches_upstream_bytes() {
        let count: u64 = 0x0102_0304_0506;
        let mut out = Vec::new();
        {
            let mut writer = ServerWriter::new_plain(&mut out)
                .activate_multiplex()
                .unwrap();
            writer.send_msg_block_stats(count).unwrap();
            writer.flush().unwrap();
        }
        let mut expected = vec![8, 0, 0, 18];
        expected.extend_from_slice(&(count as i64).to_le_bytes());
        assert!(
            out.ends_with(&expected),
            "expected MSG_BLOCK_STATS frame {expected:02x?} at the tail of {out:02x?}"
        );
    }

    /// WHY: an unmultiplexed stream has no message channel; upstream never
    /// sends MSG_BLOCK_STATS without multiplexing, so plain mode stays silent.
    #[test]
    fn block_stats_on_plain_writer_writes_nothing() {
        let mut out = Vec::new();
        {
            let mut writer = ServerWriter::new_plain(&mut out);
            writer.send_msg_block_stats(5).unwrap();
            writer.flush().unwrap();
        }
        assert!(out.is_empty());
    }
}
