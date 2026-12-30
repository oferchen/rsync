//! The QUIC I/O thread: owns the UDP socket and drives the `quinn-proto`
//! state machines (datagrams, timers, transmits) plus the facade buffers.
//!
//! One driver serves every connection on its endpoint. A client endpoint
//! carries exactly the one connection it dialled; a server endpoint accepts
//! any number, each with its own facade [`Shared`] state, and hands each to
//! [`QuicAcceptor::accept`](super::QuicAcceptor::accept) once its
//! bidirectional stream exists.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use quinn_proto::{
    Connection, ConnectionError, ConnectionHandle, DatagramEvent, Dir, EcnCodepoint, Endpoint,
    EndpointConfig, Event, FinishError, ReadError, ReadableError, ServerConfig, StreamEvent,
    StreamId, Transmit, WriteError,
};

use super::admission::{Admission, RetryPolicy};
use super::error::CloseReason;
use super::udp::{self, UdpIo, Waker};
use super::{DATAGRAM_BUF, Hub, MAX_SLEEP, RECV_HIGH_WATER, Shared, Terminal, error};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Client,
    Server,
}

/// Connections a server endpoint holds that the application has not yet
/// accepted: those still handshaking plus those queued for
/// [`QuicAcceptor::accept`](super::QuicAcceptor::accept). Further incoming
/// connections are refused until the backlog drains, the QUIC counterpart of
/// a TCP listener's `listen(2)` backlog, so a peer flooding handshakes cannot
/// grow the endpoint's state without bound.
pub(super) const ACCEPT_BACKLOG: usize = 128;

/// QUIC version 1 (RFC 9000 section 15).
const QUIC_V1: u32 = 1;

/// Datagrams handled per wake-up before the driver services timers and facade
/// writes again, so a firehose peer cannot starve them.
const BURST_MAX: usize = 256;

/// How long the end of a stream may wait for a peer that takes no more data.
///
/// upstream: io.c:noop_io_until_death() bounds the last wait for the peer with
/// set_io_timeout(60), so that nothing hangs around forever.
pub const FINISH_STALL_LIMIT: Duration = Duration::from_secs(60);

/// How long a handshake may take: a dial without `--contimeout`, and every
/// connection that a client begins with the daemon. The idle timeout is much
/// longer and must not hold a half-open connection.
pub(super) const HANDSHAKE_LIMIT: Duration = Duration::from_secs(30);

/// Watches the end of a stream whose peer has not acknowledged all of it.
///
/// A peer that is gone is the idle timeout's business. This covers a peer that
/// is there but does not read: flow control then lets nothing more out.
#[derive(Clone, Copy, Debug)]
struct Stall {
    /// STREAM frames sent when `since` was taken.
    frames: u64,
    since: Instant,
    limit: Duration,
}

impl Stall {
    /// Restarts the wait if stream data has gone out since the last look.
    fn observe(previous: Option<Self>, frames: u64, limit: Duration, now: Instant) -> Self {
        let since = match previous {
            Some(stall) if stall.frames == frames => stall.since,
            _ => now,
        };
        Self {
            frames,
            since,
            limit,
        }
    }

    /// When the wait is over.
    fn deadline(self) -> Instant {
        self.since + self.limit
    }
}

/// One received datagram, copied out of the receive batch.
struct Incoming {
    from: SocketAddr,
    local_ip: Option<IpAddr>,
    ecn: Option<EcnCodepoint>,
    data: BytesMut,
}

/// Per-connection driver bookkeeping.
struct ConnDriver {
    handle: ConnectionHandle,
    conn: Connection,
    shared: Arc<Shared>,
    stream: Option<StreamId>,
    readable: bool,
    fin_sent: bool,
    close_sent: bool,
    /// How the connection ended, until the facade has the data that arrived
    /// before. The peer has the acknowledgement for that data, so it is lost
    /// if the facade does not get it now.
    lost: Option<Terminal>,
    /// Set while the facade waits for the end of its stream.
    stall: Option<Stall>,
    /// When a connection without a stream is given up; `None` for a limit
    /// beyond the range of the clock.
    handshake_by: Option<Instant>,
}

impl ConnDriver {
    fn new(
        handle: ConnectionHandle,
        conn: Connection,
        shared: Arc<Shared>,
        handshake_by: Option<Instant>,
    ) -> Self {
        Self {
            handle,
            conn,
            shared,
            stream: None,
            readable: false,
            fin_sent: false,
            close_sent: false,
            lost: None,
            stall: None,
            handshake_by,
        }
    }

    /// When the handshake is overdue, as long as it is not complete.
    fn handshake_deadline(&self) -> Option<Instant> {
        self.handshake_by
            .filter(|_| self.stream.is_none() && !self.close_sent)
    }

    /// Gives up a handshake that takes too long. Returns whether it did.
    fn give_up_overdue_handshake(&mut self, now: Instant, hub: &Hub) -> bool {
        if self.handshake_deadline().is_none_or(|by| now < by) {
            return false;
        }
        let mut st = self.shared.lock();
        st.terminal
            .get_or_insert_with(|| lost_terminal(&ConnectionError::TimedOut, hub));
        st.close_requested = true;
        self.shared.cond.notify_all();
        true
    }

    /// Gives the connection up if its stream is about to end and made no
    /// progress for the limit, [`FINISH_STALL_LIMIT`] unless
    /// [`super::QuicStream::limit_stall`] set another. Returns whether it did.
    fn give_up_if_stalled(&mut self, now: Instant) -> bool {
        let mut st = self.shared.lock();
        let waiting = !st.send_finished && !st.send_stopped && st.terminal.is_none();
        let finish_limit = st.send_fin.then_some(FINISH_STALL_LIMIT);
        let Some(limit) = st.stall_limit.or(finish_limit).filter(|_| waiting) else {
            self.stall = None;
            return false;
        };
        let frames = self.conn.stats().frame_tx.stream;
        let stall = Stall::observe(self.stall, frames, limit, now);
        self.stall = Some(stall);
        if now < stall.deadline() {
            return false;
        }
        st.terminal = Some(Terminal::Error(error::peer_stopped_reading()));
        st.close_requested = true;
        self.shared.cond.notify_all();
        true
    }

    /// Marks this connection's facade as finished: records `fault` as the
    /// terminal state unless one is already set, then wakes every waiter.
    fn release(&self, fault: Option<&error::TransportFault>) {
        let mut st = self.shared.lock();
        if st.terminal.is_none()
            && let Some(fault) = fault
        {
            st.terminal = Some(Terminal::Error(fault.clone()));
        }
        st.drained = true;
        self.shared.cond.notify_all();
    }
}

/// How the loss of a connection for `reason` ends its facade. A timeout after
/// refused sends names the send error, the likeliest cause of the silence.
fn lost_terminal(reason: &ConnectionError, hub: &Hub) -> Terminal {
    let mut terminal = Terminal::from_loss(reason);
    if let (ConnectionError::TimedOut, Terminal::Error(fault)) = (reason, &mut terminal)
        && let Some(note) = hub.send_errors().stall_note()
    {
        fault.append(&note);
    }
    terminal
}

/// The I/O thread: owns the UDP socket and the quinn-proto state machines.
struct Driver {
    udp: UdpIo,
    endpoint: Endpoint,
    conns: Vec<ConnDriver>,
    hub: Arc<Hub>,
    role: Role,
    /// Whether this endpoint OPENS each connection's single bidirectional
    /// stream (speaks first) rather than accepting a peer-opened one. Both
    /// client-first (request/reply) and server-first (rsync daemon greeting)
    /// exchanges need the speaker to be the opener to avoid the
    /// frameless-stream deadlock.
    opens_stream: bool,
    /// When a server endpoint answers a new connection with a Retry.
    retry: RetryPolicy,
    /// Scratch buffer `poll_transmit`/`Endpoint::handle` write packets into.
    buf: Vec<u8>,
    /// Datagrams of the current receive batch, reused across batches.
    inbox: Vec<Incoming>,
    /// Lowest GSO segment limit seen so far, published to the hub so a
    /// facade thread can trace a runtime fallback.
    gso_segments: usize,
}

impl Driver {
    fn run(mut self) {
        let fault = self.drive().err().map(|err| error::io_fault(&err));
        for c in &self.conns {
            c.release(fault.as_ref());
        }
        let mut hub = self.hub.lock();
        hub.driver_exited = true;
        hub.fault = fault;
        self.hub.cond.notify_all();
    }

    fn drive(&mut self) -> io::Result<()> {
        loop {
            #[cfg(test)]
            let ahead = self.hub.clock_ahead();
            let now = self.hub.now();
            self.pump(now)?;
            let gave_up = self.give_up_overdue(now);
            #[cfg(test)]
            self.hub.clock_was_used(ahead);
            if gave_up {
                continue;
            }
            self.release_drained();
            if self.done() {
                return Ok(());
            }
            let deadline = self.next_deadline();
            if let Some(d) = deadline
                && d <= now
            {
                self.fire_timeouts(now);
                continue;
            }
            if !self.enter_sleep() {
                continue;
            }
            // One sleep bounded by the earliest quinn timer and MAX_SLEEP,
            // then whatever else is queued, as one batch.
            let wait = deadline.map_or(MAX_SLEEP, |d| {
                MAX_SLEEP.min(d.saturating_duration_since(self.hub.now()))
            });
            let received = self.receive(wait);
            self.hub.lock().sleeping = false;
            received?;
            let now = self.hub.now();
            if deadline.is_some_and(|d| d <= now) {
                self.fire_timeouts(now);
            }
        }
    }

    /// Runs every driver sub-step until none makes progress; the sub-steps
    /// feed each other (facade bytes become stream frames become transmits).
    fn pump(&mut self, now: Instant) -> io::Result<()> {
        loop {
            let mut progress = self.pump_facade(now);
            progress |= self.pump_events();
            progress |= self.drain_recv();
            progress |= self.flush_transmits(now)?;
            if !progress {
                return Ok(());
            }
        }
    }

    /// Drops every connection that has fully drained, telling its facade.
    fn release_drained(&mut self) {
        self.conns.retain(|c| {
            if c.conn.is_drained() {
                c.release(None);
                false
            } else {
                true
            }
        });
    }

    /// A client endpoint exits once its one connection has drained; a server
    /// endpoint exits once its acceptor is gone and every connection it
    /// accepted has drained.
    fn done(&self) -> bool {
        if !self.conns.is_empty() {
            return false;
        }
        match self.role {
            Role::Client => true,
            Role::Server => self.hub.lock().accept_closed,
        }
    }

    fn next_deadline(&mut self) -> Option<Instant> {
        self.conns
            .iter_mut()
            .flat_map(|c| {
                [
                    c.conn.poll_timeout(),
                    c.stall.map(Stall::deadline),
                    c.handshake_deadline(),
                ]
            })
            .flatten()
            .min()
    }

    /// Gives up every connection whose begin or end is overdue.
    fn give_up_overdue(&mut self, now: Instant) -> bool {
        let mut any = false;
        for c in &mut self.conns {
            any |= c.give_up_overdue_handshake(now, &self.hub) || c.give_up_if_stalled(now);
        }
        any
    }

    fn fire_timeouts(&mut self, now: Instant) {
        for c in &mut self.conns {
            if c.conn.poll_timeout().is_some_and(|t| t <= now) {
                c.conn.handle_timeout(now);
            }
        }
    }

    /// Returns `false` (and consumes the pending flag) if facade work arrived
    /// after the last pump, in which case the caller must not sleep.
    fn enter_sleep(&self) -> bool {
        let mut hub = self.hub.lock();
        if hub.pending {
            hub.pending = false;
            return false;
        }
        hub.sleeping = true;
        true
    }

    /// Applies facade intents on every connection: queued bytes, FIN, and
    /// close requests.
    fn pump_facade(&mut self, now: Instant) -> bool {
        // A server whose acceptor is gone closes every connection nobody will
        // ever accept; those already handed out keep running.
        let orphan_unaccepted = self.role == Role::Server && self.hub.lock().accept_closed;
        let mut progress = false;
        for c in &mut self.conns {
            let mut st = c.shared.lock();
            if let Some(id) = c.stream {
                while !st.send.is_empty() {
                    let (front, back) = st.send.as_slices();
                    let chunk: &[u8] = if front.is_empty() { back } else { front };
                    match c.conn.send_stream(id).write(chunk) {
                        Ok(n) => {
                            st.send.drain(..n);
                            progress = true;
                            c.shared.cond.notify_all();
                        }
                        Err(WriteError::Blocked) => break,
                        Err(WriteError::Stopped(_) | WriteError::ClosedStream) => {
                            st.send.clear();
                            st.send_stopped = true;
                            c.shared.cond.notify_all();
                            break;
                        }
                    }
                }
                if st.send_fin && st.send.is_empty() && !c.fin_sent {
                    c.fin_sent = true;
                    progress = true;
                    match c.conn.send_stream(id).finish() {
                        Ok(()) => {}
                        Err(FinishError::Stopped(_) | FinishError::ClosedStream) => {
                            st.send_stopped = true;
                            c.shared.cond.notify_all();
                        }
                    }
                }
            }
            let orphaned = orphan_unaccepted && !st.accepted;
            if (st.close_requested || st.shutdown || orphaned) && !c.close_sent {
                c.close_sent = true;
                progress = true;
                let reason = if orphaned {
                    CloseReason::NotServed
                } else if st.send_finished {
                    CloseReason::Finished
                } else {
                    CloseReason::Aborted
                };
                c.conn
                    .close(now, reason.code(), Bytes::from_static(reason.text()));
            }
        }
        progress
    }

    /// Shuttles connection<->endpoint events and application events.
    fn pump_events(&mut self) -> bool {
        let mut progress = false;
        for c in &mut self.conns {
            while let Some(event) = c.conn.poll_endpoint_events() {
                progress = true;
                if let Some(conn_event) = self.endpoint.handle_event(c.handle, event) {
                    c.conn.handle_event(conn_event);
                }
            }
            while let Some(event) = c.conn.poll() {
                progress = true;
                match event {
                    Event::Stream(StreamEvent::Readable { .. } | StreamEvent::Opened { .. }) => {
                        c.readable = true;
                    }
                    Event::Stream(StreamEvent::Finished { id }) if c.stream == Some(id) => {
                        c.shared.lock().send_finished = true;
                        c.shared.cond.notify_all();
                    }
                    Event::Stream(StreamEvent::Stopped { id, .. }) if c.stream == Some(id) => {
                        c.shared.lock().send_stopped = true;
                        c.shared.cond.notify_all();
                    }
                    Event::ConnectionLost { reason } => {
                        c.lost = Some(lost_terminal(&reason, &self.hub));
                    }
                    _ => {}
                }
            }
            if c.stream.is_none() && !c.conn.is_handshaking() {
                // A QUIC stream only becomes visible to its peer once a frame
                // is sent on it, so the party that speaks first must be the
                // one that OPENS the single bidirectional stream - otherwise
                // the peer's `accept` blocks on a frameless stream while the
                // opener waits to read, and both sides deadlock. The rsync
                // daemon is server-speaks-first (it writes the `@RSYNCD:`
                // greeting before the client sends anything), so its acceptor
                // opens and the client connecting to it accepts.
                let opened = if self.opens_stream {
                    c.conn.streams().open(Dir::Bi)
                } else {
                    c.conn.streams().accept(Dir::Bi)
                };
                if let Some(id) = opened {
                    c.stream = Some(id);
                    c.readable = true;
                    progress = true;
                    let peer = c.conn.remote_address();
                    {
                        let mut st = c.shared.lock();
                        st.stream_ready = true;
                        st.peer = Some(peer);
                        // A client endpoint's driver runs one connection, so
                        // the suite it last keyed is the negotiated one.
                        if self.role == Role::Client {
                            st.negotiated_suite = super::cipher::keyed_suite();
                        }
                        c.shared.cond.notify_all();
                    }
                    if self.role == Role::Server {
                        let mut hub = self.hub.lock();
                        if !hub.accept_closed {
                            hub.queue.push_back(Arc::clone(&c.shared));
                            self.hub.cond.notify_all();
                        }
                    }
                }
            }
        }
        progress
    }

    /// Moves ordered stream data into each facade buffer, up to the
    /// high-water mark; beyond it the data stays in quinn so flow control
    /// throttles the peer.
    ///
    /// A lost connection has no peer to throttle and quinn drops its data
    /// soon, so the facade gets all of it at once, and only then the end. The
    /// flow-control window bounds the amount.
    fn drain_recv(&mut self) -> bool {
        let mut progress = false;
        for c in &mut self.conns {
            let lost = c.lost.take();
            if let Some(id) = c.stream
                && (c.readable || lost.is_some())
            {
                progress |= Self::drain_stream(c, id, lost.is_some());
            }
            if let Some(terminal) = lost {
                c.shared.lock().terminal.get_or_insert(terminal);
                c.shared.cond.notify_all();
                progress = true;
            }
        }
        progress
    }

    /// Moves the data of one stream, all of it if `everything` is set.
    fn drain_stream(c: &mut ConnDriver, id: StreamId, everything: bool) -> bool {
        let mut st = c.shared.lock();
        if st.recv_len >= RECV_HIGH_WATER && !everything {
            st.recv_paused = true;
            return false;
        }
        let mut delivered = false;
        match c.conn.recv_stream(id).read(true) {
            Ok(mut chunks) => {
                loop {
                    if st.recv_len >= RECV_HIGH_WATER && !everything {
                        st.recv_paused = true;
                        break;
                    }
                    match chunks.next(usize::MAX) {
                        Ok(Some(chunk)) => {
                            st.recv_len += chunk.bytes.len();
                            st.recv.push_back(chunk.bytes);
                            delivered = true;
                        }
                        Ok(None) => {
                            st.recv_fin = true;
                            c.readable = false;
                            delivered = true;
                            break;
                        }
                        Err(ReadError::Blocked) => {
                            c.readable = false;
                            break;
                        }
                        Err(ReadError::Reset(code)) => {
                            if st.terminal.is_none() {
                                st.terminal = Some(Terminal::Error(error::stream_reset(code)));
                            }
                            c.readable = false;
                            delivered = true;
                            break;
                        }
                    }
                }
                // Flow-control (MAX_STREAM_DATA) updates ride the next
                // flush_transmits pass.
                let _ = chunks.finalize();
                if delivered {
                    c.shared.cond.notify_all();
                }
            }
            Err(ReadableError::ClosedStream | ReadableError::IllegalOrderedRead) => {
                c.readable = false;
            }
        }
        delivered
    }

    /// Sends every packet each connection wants on the wire right now.
    fn flush_transmits(&mut self, now: Instant) -> io::Result<bool> {
        let mut progress = false;
        // quinn-udp drops to one segment when the kernel rejects a GSO send,
        // and its own log of that is compiled out.
        let gso = self.udp.gso_segments();
        if gso < self.gso_segments {
            self.gso_segments = gso;
            self.hub
                .gso_segments
                .store(gso, std::sync::atomic::Ordering::Relaxed);
        }
        // Several datagrams per transmit: a GSO train leaves in one sendmsg.
        let max_datagrams = self.udp.max_transmit_segments();
        for c in &mut self.conns {
            loop {
                self.buf.clear();
                let Some(t) = c.conn.poll_transmit(now, max_datagrams, &mut self.buf) else {
                    break;
                };
                progress = true;
                #[cfg(test)]
                if t.segment_size.is_some() {
                    self.hub
                        .gso_trains
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                transmit(&self.udp, &self.hub, &t, &self.buf[..t.size])?;
            }
        }
        Ok(progress)
    }

    /// Sleeps up to `wait` (or until woken) for datagrams, then keeps
    /// draining the socket without blocking, up to [`BURST_MAX`] datagrams.
    /// Feeding a burst to the state machines as a batch gives one pump pass
    /// and one coalesced set of ACKs per burst instead of per datagram.
    fn receive(&mut self, wait: std::time::Duration) -> io::Result<()> {
        let mut timeout = Some(wait);
        let mut inbox = std::mem::take(&mut self.inbox);
        let mut handled = 0;
        let result = loop {
            if handled >= BURST_MAX {
                break Ok(());
            }
            match self.udp.recv(timeout.take()) {
                Ok(batch) if batch.is_empty() => break Ok(()),
                Ok(batch) => inbox.extend(batch.datagrams().map(|(meta, data)| Incoming {
                    from: meta.addr,
                    local_ip: meta.dst_ip,
                    ecn: udp::ecn_of(meta),
                    data: BytesMut::from(data),
                })),
                Err(err) => break Err(err),
            }
            handled += inbox.len();
            let now = self.hub.now();
            if let Err(err) = inbox
                .drain(..)
                .try_for_each(|incoming| self.handle_datagram(now, incoming))
            {
                break Err(err);
            }
        };
        inbox.clear();
        self.inbox = inbox;
        result
    }

    /// Whether a server endpoint may take on another connection now.
    fn has_backlog_room(&self) -> bool {
        let unaccepted = self
            .conns
            .iter()
            .filter(|c| !c.shared.lock().accepted)
            .count();
        unaccepted < ACCEPT_BACKLOG
    }

    /// Connections on this endpoint still in their handshake: the load
    /// [`RetryPolicy::UnderLoad`] measures.
    fn handshaking(&self) -> usize {
        self.conns
            .iter()
            .filter(|c| c.conn.is_handshaking())
            .count()
    }

    /// Starts the handshake for an admitted connection attempt, or answers it
    /// with a stateless Retry when the policy calls for one.
    fn admit(&mut self, now: Instant, incoming: quinn_proto::Incoming) -> io::Result<()> {
        let admission = self
            .retry
            .admit(incoming.remote_address_validated(), self.handshaking());
        if admission == Admission::Retry {
            // `admit` retries only an unvalidated address, for which quinn
            // guarantees `may_retry`, so the error arm is unreachable; ignoring
            // the attempt there still releases its endpoint state.
            match self.endpoint.retry(incoming, &mut self.buf) {
                Ok(t) => transmit(&self.udp, &self.hub, &t, &self.buf[..t.size])?,
                Err(err) => self.endpoint.ignore(err.into_incoming()),
            }
            return Ok(());
        }
        // An attempt that may not be retried already echoed a Retry token.
        let retry_validated = !incoming.may_retry();
        match self.endpoint.accept(incoming, now, &mut self.buf, None) {
            Ok((handle, conn)) => {
                let shared = Arc::new(Shared::new());
                shared.lock().retry_validated = retry_validated;
                let handshake_by = now.checked_add(HANDSHAKE_LIMIT);
                self.conns
                    .push(ConnDriver::new(handle, conn, shared, handshake_by));
            }
            Err(err) => {
                if let Some(t) = err.response {
                    transmit(&self.udp, &self.hub, &t, &self.buf[..t.size])?;
                }
            }
        }
        Ok(())
    }

    /// Feeds one datagram to the endpoint and dispatches the outcome.
    fn handle_datagram(&mut self, now: Instant, incoming: Incoming) -> io::Result<()> {
        self.buf.clear();
        match self.endpoint.handle(
            now,
            incoming.from,
            incoming.local_ip,
            incoming.ecn,
            incoming.data,
            &mut self.buf,
        ) {
            Some(DatagramEvent::ConnectionEvent(ch, event)) => {
                if let Some(c) = self.conns.iter_mut().find(|c| c.handle == ch) {
                    c.conn.handle_event(event);
                }
            }
            Some(DatagramEvent::NewConnection(incoming)) => {
                let admit = self.role == Role::Server
                    && self.has_backlog_room()
                    && !self.hub.lock().accept_closed;
                self.buf.clear();
                if admit {
                    self.admit(now, incoming)?;
                } else {
                    let t = self.endpoint.refuse(incoming, &mut self.buf);
                    transmit(&self.udp, &self.hub, &t, &self.buf[..t.size])?;
                }
            }
            Some(DatagramEvent::Response(t)) => {
                transmit(&self.udp, &self.hub, &t, &self.buf[..t.size])?;
            }
            None => {}
        }
        Ok(())
    }
}

/// Sends one transmit. A transmit the kernel refuses is recorded on the hub
/// and left to QUIC loss recovery, as `quinn-udp`'s own `send` would; only a
/// failure of the socket wait itself ends the driver.
fn transmit(udp: &UdpIo, hub: &Hub, t: &Transmit, contents: &[u8]) -> io::Result<()> {
    if let udp::Sent::Dropped(e) = udp.send(t, contents)? {
        hub.send_errors().record(&e);
    }
    Ok(())
}

/// Takes over `socket` and builds the quinn-proto endpoint on it.
///
/// Path-MTU discovery is enabled exactly when the socket sets the
/// don't-fragment bit: an unprotected probe could otherwise be fragmented in
/// flight and falsely validate a size the path cannot carry unfragmented.
pub(super) fn bind_endpoint(
    socket: UdpSocket,
    server_config: Option<Arc<ServerConfig>>,
) -> io::Result<(Endpoint, UdpIo, Waker)> {
    let mut config = EndpointConfig::default();
    // quinn also speaks six drafts of QUIC, which no peer of ours uses.
    config.supported_versions(vec![QUIC_V1]);
    let config = Arc::new(config);
    let max_udp_payload = usize::try_from(config.get_max_udp_payload_size())
        .unwrap_or(DATAGRAM_BUF)
        .min(DATAGRAM_BUF);
    #[cfg(not(test))]
    let (udp, waker) = UdpIo::new(socket, max_udp_payload)?;
    #[cfg(test)]
    let (udp, waker) = if SINGLE_DATAGRAM.get() {
        UdpIo::single_datagram(socket, max_udp_payload)?
    } else {
        UdpIo::new(socket, max_udp_payload)?
    };
    logging::debug_log!(
        Connect,
        1,
        "quic udp offload: gso={} gro={} batch={} may_fragment={}",
        udp.gso_segments(),
        udp.gro_segments(),
        udp::RECV_BATCH,
        udp.may_fragment()
    );
    let endpoint = Endpoint::new(config, server_config, !udp.may_fragment(), None);
    Ok((endpoint, udp, waker))
}

#[cfg(test)]
thread_local! {
    /// Endpoints bound on this thread never build GSO trains; see
    /// [`UdpIo::single_datagram`].
    pub(super) static SINGLE_DATAGRAM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Spawns the driver thread and builds the shared endpoint handle.
///
/// `conn` is the connection a client endpoint dialled, the facade state its
/// stream will use, and how long the handshake may take; a server endpoint
/// passes `None` and accepts its connections as they arrive, sending Retry as
/// `retry` directs.
pub(super) fn spawn_io(
    (endpoint, udp, waker): (Endpoint, UdpIo, Waker),
    role: Role,
    opens_stream: bool,
    retry: RetryPolicy,
    conn: Option<(ConnectionHandle, Connection, Arc<Shared>, Duration)>,
) -> io::Result<Arc<Hub>> {
    let gso_segments = udp.gso_segments();
    let hub = Arc::new(Hub::new(waker, role, gso_segments));
    let driver = Driver {
        udp,
        endpoint,
        conns: conn
            .map(|(handle, c, shared, limit)| {
                ConnDriver::new(handle, c, shared, hub.now().checked_add(limit))
            })
            .into_iter()
            .collect(),
        hub: Arc::clone(&hub),
        role,
        opens_stream,
        retry,
        buf: Vec::with_capacity(DATAGRAM_BUF),
        inbox: Vec::new(),
        gso_segments,
    };
    let handle = std::thread::Builder::new()
        .name("quic-io".to_owned())
        .spawn(move || driver.run())?;
    hub.set_thread(handle);
    Ok(hub)
}

#[cfg(test)]
mod tests {
    use super::super::{QuicConnector, QuicServerIdentity, QuicServerSetup};
    use super::*;
    use std::net::Ipv4Addr;

    /// A quinn endpoint and its connection, without a socket.
    struct Side {
        endpoint: Endpoint,
        address: SocketAddr,
        conn: Option<(ConnectionHandle, Connection)>,
    }

    impl Side {
        fn new(server: Option<Arc<ServerConfig>>, port: u16) -> Self {
            let config = Arc::new(EndpointConfig::default());
            Self {
                endpoint: Endpoint::new(config, server, false, None),
                address: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                conn: None,
            }
        }

        fn conn(&mut self) -> &mut Connection {
            &mut self.conn.as_mut().expect("a connection").1
        }

        /// Everything this side wants to send now, one datagram per entry.
        fn datagrams(&mut self, now: Instant) -> Vec<Vec<u8>> {
            let Some((handle, conn)) = &mut self.conn else {
                return Vec::new();
            };
            while let Some(event) = conn.poll_endpoint_events() {
                if let Some(event) = self.endpoint.handle_event(*handle, event) {
                    conn.handle_event(event);
                }
            }
            let mut sent = Vec::new();
            let mut buf = Vec::new();
            while let Some(transmit) = conn.poll_transmit(now, 1, &mut buf) {
                sent.push(buf[..transmit.size].to_vec());
                buf.clear();
            }
            sent
        }

        fn receive(&mut self, now: Instant, from: SocketAddr, datagram: &[u8]) {
            let mut buf = Vec::new();
            let data = BytesMut::from(datagram);
            match self.endpoint.handle(now, from, None, None, data, &mut buf) {
                Some(DatagramEvent::NewConnection(incoming)) => {
                    let accepted = self.endpoint.accept(incoming, now, &mut buf, None);
                    self.conn = Some(accepted.expect("accept"));
                }
                Some(DatagramEvent::ConnectionEvent(_, event)) => self.conn().handle_event(event),
                _ => {}
            }
        }
    }

    /// Delivers datagrams both ways until neither side has any left.
    fn exchange(now: Instant, client: &mut Side, server: &mut Side) {
        loop {
            let (up, down) = (client.datagrams(now), server.datagrams(now));
            if up.is_empty() && down.is_empty() {
                return;
            }
            for datagram in up {
                server.receive(now, client.address, &datagram);
            }
            for datagram in down {
                client.receive(now, server.address, &datagram);
            }
        }
    }

    /// `finish` succeeds only because the driver sees the acknowledged FIN
    /// before the close. A peer that closes at once sends both in one packet,
    /// and quinn must report them in that order.
    #[test]
    fn an_acknowledged_fin_is_reported_before_the_close_in_the_same_packet() {
        let setup = QuicServerSetup::server_first(&QuicServerIdentity::Ephemeral, None)
            .expect("server setup");
        let connector = QuicConnector::new(setup.certificate()).expect("connector");
        let mut server = Side::new(Some(Arc::clone(&setup.config)), 4433);
        let mut client = Side::new(None, 4434);
        let now = Instant::now();
        let dialled = client
            .endpoint
            .connect(now, connector.config, server.address, "localhost")
            .expect("connect");
        client.conn = Some(dialled);
        exchange(now, &mut client, &mut server);

        // The server opens the stream, as the daemon does, and both sides know it.
        let id = server.conn().streams().open(Dir::Bi).expect("open");
        server.conn().send_stream(id).write(b"hi").expect("write");
        exchange(now, &mut client, &mut server);
        assert_eq!(client.conn().streams().accept(Dir::Bi), Some(id));
        while client.conn().poll().is_some() {}

        client.conn().send_stream(id).finish().expect("finish");
        for datagram in client.datagrams(now) {
            server.receive(now, client.address, &datagram);
        }
        // No acknowledgement has left yet, so it goes with the close.
        server
            .conn()
            .close(now, CloseReason::Finished.code(), Bytes::new());
        let last = server.datagrams(now);
        assert_eq!(
            last.len(),
            1,
            "the acknowledgement must travel with the close"
        );
        client.receive(now, server.address, &last[0]);

        let first = client.conn().poll();
        assert!(
            matches!(first, Some(Event::Stream(StreamEvent::Finished { id: done })) if done == id),
            "{first:?}"
        );
        let second = client.conn().poll();
        assert!(
            matches!(second, Some(Event::ConnectionLost { .. })),
            "{second:?}"
        );
    }

    /// A slow peer that still takes data is not a stalled one, however long
    /// the whole stream takes.
    #[test]
    fn a_stall_counts_from_the_last_stream_frame() {
        let start = Instant::now();
        let first = Stall::observe(None, 5, FINISH_STALL_LIMIT, start);
        assert_eq!(first.deadline(), start + FINISH_STALL_LIMIT);

        let later = start + FINISH_STALL_LIMIT / 2;
        let silent = Stall::observe(Some(first), 5, FINISH_STALL_LIMIT, later);
        assert_eq!(silent.deadline(), first.deadline());
        let moving = Stall::observe(Some(first), 6, FINISH_STALL_LIMIT, later);
        assert_eq!(moving.deadline(), later + FINISH_STALL_LIMIT);
    }

    /// A send the kernel refuses (broadcast without `SO_BROADCAST`) must not
    /// end the driver. It is counted on the hub, its errno is traced once
    /// however often it recurs, and a later idle timeout can name it.
    #[test]
    fn refused_transmit_is_recorded_not_fatal() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let (udp, waker) = UdpIo::new(socket, 1472).expect("udp");
        let hub = Hub::new(waker, Role::Client, udp.gso_segments());
        let payload = [0u8; 32];
        let t = Transmit {
            destination: SocketAddr::from((Ipv4Addr::BROADCAST, 9)),
            ecn: None,
            size: payload.len(),
            segment_size: None,
            src_ip: None,
        };
        transmit(&udp, &hub, &t, &payload).expect("first refused send is not fatal");
        transmit(&udp, &hub, &t, &payload).expect("second refused send is not fatal");
        let mut errors = hub.send_errors();
        assert_eq!(errors.untraced().count(), 1);
        let note = errors.stall_note().expect("refusals recorded");
        assert!(note.starts_with("2 UDP send error(s), last: "), "{note}");
    }
}
