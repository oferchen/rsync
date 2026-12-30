//! The connection's transport core: the one place bytes cross the wire.
//!
//! Upstream's `perform_io()` is the only code that reads or writes the
//! transfer descriptors (upstream: io.c:1118-1121). It reads into the fixed
//! 32 KiB `iobuf.in` (io.c:1695) whenever that buffer has room - including
//! while it waits to write - and writes whatever output is pending. [`Core`]
//! is that function's home in oc: the reader stack and the writer stack each
//! sit on a handle to the same core ([`CoreReader`], [`CoreWriter`]), so a
//! write that has to wait still collects the peer's input, and that input is
//! already buffered when the reader stack next asks for it.
//!
//! Output accounting lives here too: the core counts `stats.total_written`
//! and paces `--bwlimit` on every byte it hands the transport, as perform_io
//! does (upstream: io.c:1022, io.c:1047-1050). That lets it write the multiplex
//! output buffer out itself whenever it is about to wait for input
//! (upstream: io.c:805-807), with no flush from the code that filled it.
//!
//! A read never waits for output alone. What the transport has no room for
//! stays in a backlog, and the wait for input also waits for room for it, as
//! perform_io() polls both directions whatever its caller needs.
//!
//! The receiving side's writes do not wait either ([`Core::keep_output`]). It is
//! one thread here and two processes in rsync, whose receiver goes on reading
//! while the generator waits for room (upstream: main.c do_recv()).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bandwidth::BandwidthLimiter;
use fast_io::transport::Transport;
use protocol::iobuf::{IN_BUFFER_SIZE, InBuf};

use super::timeout::IoTimeout;
use crate::ForkPoint;
use crate::shared::TransferDeadline;
use crate::writer::SharedMuxOut;

/// One connection's transport, input buffer and wire counters.
pub(crate) struct Core<'a> {
    transport: Box<dyn Transport + 'a>,
    input: InBuf,
    /// Bytes the handshake already took off the transport, served before
    /// anything new is read.
    pending: Vec<u8>,
    /// `stats.total_read`, once input buffering has started; until then reads
    /// are raw and uncounted (upstream: io.c:2292-2296 read_buf() bypasses
    /// perform_io() while `iobuf.in_fd < 0`).
    read_counter: Option<Arc<AtomicU64>>,
    /// The peer closed its output; no more input will arrive
    /// (upstream: io.c:975 sets `iobuf.in_fd = -2`).
    in_eof: bool,
    /// `--timeout`, checked whenever a wait comes back empty.
    timeout: IoTimeout,
    /// `stats.total_written`, once output accounting has started; until then
    /// writes are uncounted, like the setup exchange upstream writes with
    /// safe_write() (io.c:1047 counts only inside perform_io()).
    write_counter: Option<Arc<AtomicU64>>,
    /// The `--bwlimit` pacing of this side's writes (upstream: io.c:1022 clamps each write
    /// to `bwlimit_writemax`, io.c:1050 sleep_for_bwlimit()).
    limiter: Option<BandwidthLimiter>,
    /// When the next write may go out, while the last one still owes the
    /// bandwidth limit time.
    resume_at: Option<Instant>,
    /// The `--stop-at` / `--stop-after` time (upstream: io.c perform_io()
    /// checks `stop_at_utime` in every pass).
    stop_at: Option<TransferDeadline>,
    /// The run has failed and only its exit report still goes out: a stop
    /// request has done its work and must not cut the report off.
    closing: bool,
    /// The multiplexed output buffer, written out before every wait for input
    /// (upstream: io.c:805-807 arms `iobuf.out` whenever it holds data).
    mux: Option<SharedMuxOut>,
    /// Output the transport had no room for. It leaves ahead of everything
    /// written later.
    backlog: VecDeque<u8>,
    /// Where the size of the backlog is shown when a write may add to it instead
    /// of waiting; `None` where writes wait.
    unsent: Option<Arc<AtomicUsize>>,
    /// Whether this is the sending side. Its reads may queue a keepalive on `mux`
    /// after each input, those of the receiving side only while no input comes
    /// (upstream: io.c:1762 returns for a process that is not yet sender, receiver
    /// or generator, and a forked receiver's output goes to its generator, not
    /// the peer).
    keepalive_on_read: bool,
}

/// The handle both stacks hold. Each role runs its connection on one thread,
/// so the core is shared without locking; `Rc` keeps every handle on that
/// thread, since it is neither `Send` nor `Sync`.
pub(crate) type SharedCore<'a> = Rc<RefCell<Core<'a>>>;

impl<'a> Core<'a> {
    /// A core over `transport` in raw mode, serving `pending` (bytes an
    /// earlier handshake reader buffered) before reading anything new, and
    /// bounding its waits by `timeout`.
    pub(crate) fn new(
        transport: Box<dyn Transport + 'a>,
        pending: Vec<u8>,
        timeout: IoTimeout,
    ) -> SharedCore<'a> {
        Rc::new(RefCell::new(Self {
            transport,
            input: InBuf::new(IN_BUFFER_SIZE),
            pending,
            read_counter: None,
            in_eof: false,
            timeout,
            write_counter: None,
            limiter: None,
            resume_at: None,
            stop_at: None,
            closing: false,
            mux: None,
            backlog: VecDeque::new(),
            unsent: None,
            keepalive_on_read: false,
        }))
    }

    /// Bounds the core's waits at `secs` when no `--timeout` was set
    /// (upstream: io.c:1158-1160).
    pub(crate) fn arm_timeout_if_unset(core: &SharedCore<'a>, secs: u64) {
        core.borrow_mut().timeout.arm_if_unset(secs);
    }

    /// The core's timeout in seconds, for a client that adopts the daemon's.
    pub(crate) fn shared_timeout(core: &SharedCore<'a>) -> Arc<AtomicU64> {
        core.borrow().timeout.shared_limit()
    }

    /// Reports a timeout as the generator's once `fork_point` is marked.
    pub(crate) fn name_timeout_after_fork(core: &SharedCore<'a>, fork_point: Arc<ForkPoint>) {
        core.borrow_mut().timeout.name_after_fork(fork_point);
    }

    /// Starts counting output into `write_counter` and pacing it by
    /// `limiter`, from the point upstream's writes start going through
    /// perform_io() (upstream: io.c:2828 io_start_multiplex_out(), or
    /// io_start_buffering_out() below protocol 30).
    pub(crate) fn start_output_accounting(
        core: &SharedCore<'a>,
        write_counter: Arc<AtomicU64>,
        limiter: Option<BandwidthLimiter>,
    ) {
        let mut core = core.borrow_mut();
        core.write_counter = Some(write_counter);
        core.limiter = limiter;
    }

    /// Ends the transfer once `deadline` is reached, wherever it stands
    /// (upstream: io.c perform_io(), `stop_at_utime`).
    pub(crate) fn stop_at(core: &SharedCore<'a>, deadline: Option<TransferDeadline>) {
        core.borrow_mut().stop_at = deadline;
    }

    /// Tells the core that the run has failed, so what is still written is its
    /// exit report. The bandwidth limit goes on applying to a sender's.
    ///
    /// The receiving side's report stands behind requests it has kept, which
    /// could take minutes at a low limit. They are little more than 64 KiB and
    /// go out at once. upstream: io.c perform_io() sends `iobuf.msg` ahead of
    /// `iobuf.out`, so a generator's report waits for no request.
    pub(crate) fn begin_exit(core: &SharedCore<'a>) {
        let mut core = core.borrow_mut();
        core.closing = true;
        core.stop_at = None;
        if core.unsent.is_some() {
            core.limiter = None;
            core.resume_at = None;
        }
    }

    /// `error` of a role that has ended, or the timeout if the connection was lost
    /// while this receiving side was stopped for the whole of `--timeout`. The
    /// other side has given up in that time. A side that has not lost its
    /// connection goes on after a stop, so this only names a failure.
    pub(crate) fn name_stop(core: &SharedCore<'a>, error: io::Error) -> io::Error {
        let core = core.borrow();
        let lost = match error.kind() {
            io::ErrorKind::UnexpectedEof => core.in_eof,
            io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe => true,
            _ => false,
        };
        if !lost || crate::remote_exit_code(&error).is_some() {
            return error;
        }
        core.timeout.expired_in_a_stop().unwrap_or(error)
    }

    /// Whether the connection can be watched for input while output waits.
    pub(crate) fn can_poll(core: &SharedCore<'a>) -> bool {
        core.borrow().transport.can_poll()
    }

    /// Makes writes and flushes return without waiting for room. What does not
    /// fit is kept, and `unsent` shows how many bytes that are: who writes on
    /// demand holds back while they are many.
    ///
    /// The reads send it, and [`Core::finish_output`] what is left at the end.
    pub(crate) fn keep_output(core: &SharedCore<'a>, unsent: Arc<AtomicUsize>) {
        core.borrow_mut().unsent = Some(unsent);
    }

    /// Hands the core the multiplex output buffer to write out before it
    /// waits for input.
    pub(crate) fn attach_mux(core: &SharedCore<'a>, mux: SharedMuxOut) {
        core.borrow_mut().mux = Some(mux);
    }

    /// Lets reads that needed input queue a `--timeout` keepalive on the
    /// attached multiplex output, as upstream's sender does (io.c:997-1000).
    pub(crate) fn keepalive_on_read(core: &SharedCore<'a>) {
        core.borrow_mut().keepalive_on_read = true;
    }

    /// Starts buffered, counted input, as upstream does once protocol setup
    /// is done (upstream: io.c:1681 io_start_buffering_in()). Bytes still
    /// pending from the handshake move into the input buffer and count as
    /// read, as they did when they first crossed the transport.
    pub(crate) fn start_buffering(core: &SharedCore<'a>, read_counter: Arc<AtomicU64>) {
        let mut core = core.borrow_mut();
        let pending = std::mem::take(&mut core.pending);
        read_counter.fetch_add(pending.len() as u64, Ordering::Relaxed);
        core.read_counter = Some(read_counter);
        let mut rest = &pending[..];
        while !rest.is_empty() {
            let n = core
                .input
                .fill_with(|span| {
                    let n = span.len().min(rest.len());
                    span[..n].copy_from_slice(&rest[..n]);
                    Ok(Some(n))
                })
                .expect("copying from memory cannot fail")
                .expect("an empty input buffer has room");
            rest = &rest[n..];
        }
    }

    fn buffering(&self) -> bool {
        self.read_counter.is_some()
    }

    /// Serves `out`: from the handshake's leftovers or raw from the transport
    /// before buffering starts, from the input buffer after.
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if !self.buffering() {
            return self.read_raw(out);
        }
        loop {
            if !self.input.is_empty() {
                let readable = self.input.readable();
                let n = readable.len().min(out.len());
                out[..n].copy_from_slice(&readable[..n]);
                self.input.consume(n);
                return Ok(n);
            }
            if self.in_eof || out.is_empty() {
                return Ok(0);
            }
            if let Err(e) = self.offer_output() {
                // upstream: perform_io() services a readable descriptor
                // (io.c:941-985) before a writable one (io.c:1018) in the same
                // pass, so a peer that has gone shows up as the end of its
                // input, not as a write error. Stop writing to it and let the
                // read below report what it finds.
                if !crate::is_early_close_error(&e) {
                    return Err(e);
                }
                self.mux = None;
                self.backlog.clear();
            }
            // Only the bandwidth limit leaves something over on a transport that
            // cannot be polled, and the peer may wait for it before it answers.
            if !self.backlog.is_empty() && !self.transport.can_poll() {
                self.wait(false, true)?;
                continue;
            }
            // A request at least as large as the buffer gains nothing from
            // staging, so it reads straight into the caller's slice.
            if out.len() >= self.input.capacity() {
                match self.try_read(out)? {
                    Some(0) => {
                        self.in_eof = true;
                        return Ok(0);
                    }
                    Some(n) => {
                        self.count_read(n, true)?;
                        self.check_stop_time()?;
                        return Ok(n);
                    }
                    None => {}
                }
            } else if self.fill_input(true)?.is_some() {
                self.check_stop_time()?;
                continue;
            }
            // upstream io.c perform_io selects before every read; oc reads
            // first and polls only on EAGAIN, which saves ~7,000 polls per
            // push. Same wire bytes; a deliberate performance deviation.
            self.wait(true, !self.backlog.is_empty())?;
        }
    }

    fn try_read(&mut self, out: &mut [u8]) -> io::Result<Option<usize>> {
        self.transport
            .try_read(out)
            .map_err(|error| self.timeout.or_expired(error))
    }

    /// An unbuffered read: exactly what the caller asks for, never more, so
    /// nothing is held back from the stack built after setup.
    fn read_raw(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if !self.pending.is_empty() {
            let n = self.pending.len().min(out.len());
            out[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            return Ok(n);
        }
        loop {
            if let Some(n) = self.try_read(out)? {
                return Ok(n);
            }
            self.wait(true, false)?;
        }
    }

    /// Hands `buf` to the transport, collecting the peer's input while the
    /// transport has no room (upstream: io.c:1016-1064 with io.c:941-985 in the
    /// same pass).
    ///
    /// A stop request seen before or in that wait returns before any byte of
    /// `buf` was taken, so the caller's frame stays intact.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check_stop_time()?;
        if self.unsent.is_some() {
            self.write_or_keep(buf)?;
            return Ok(buf.len());
        }
        loop {
            self.send_backlog()?;
            if self.backlog.is_empty()
                && let Some(n) = self.try_write(buf)?
            {
                return Ok(n);
            }
            self.wait(false, true)?;
        }
    }

    /// Writes what the transport has room for, with output accounting: each
    /// write is clamped to the bandwidth limiter's burst, then counted and
    /// charged by what the transport took (upstream: io.c:1022, io.c:1047-1050).
    /// `None` means that it has no room, or that the last write still owes the
    /// bandwidth limit time.
    fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
        if self.time_owed().is_some() {
            return Ok(None);
        }
        let len = match &self.limiter {
            Some(limiter) => buf.len().min(limiter.write_max_bytes().max(1)),
            None => buf.len(),
        };
        let written = self
            .transport
            .try_write(&buf[..len])
            .map_err(|error| self.write_error(error))?;
        let n = match written {
            None => return Ok(None),
            Some(0) if len > 0 => return Err(io::ErrorKind::WriteZero.into()),
            Some(n) => n,
        };
        if self.buffering() {
            self.timeout.mark_output();
        }
        if let Some(counter) = &self.write_counter {
            counter.fetch_add(n as u64, Ordering::Relaxed);
        }
        if let Some(limiter) = &mut self.limiter {
            let now = self.timeout.now();
            let owed = limiter.charge(n, now);
            self.resume_at = (!owed.is_zero()).then(|| now + owed);
        }
        Ok(Some(n))
    }

    /// The error of a write to the peer, or the timeout it stands for.
    fn write_error(&self, error: io::Error) -> io::Error {
        match self.timeout.expiry(&error) {
            Some(expired) => expired,
            None if error.kind() == io::ErrorKind::WouldBlock => error,
            None => super::PeerWriteError::wrap(error),
        }
    }

    /// How long the bandwidth limit still holds the next write back.
    fn time_owed(&self) -> Option<Duration> {
        let left = self
            .resume_at?
            .saturating_duration_since(self.timeout.now());
        (!left.is_zero()).then_some(left)
    }

    /// Fails once the `--stop-at` time has been reached (upstream: io.c
    /// perform_io(), "stopping at requested limit").
    fn check_stop_time(&self) -> io::Result<()> {
        match &self.stop_at {
            Some(stop_at) if stop_at.is_reached(self.timeout.now()) => {
                Err(TransferDeadline::as_io_error())
            }
            _ => Ok(()),
        }
    }

    /// Writes as much of the backlog as the transport has room for. The end of it
    /// is flushed, as nobody else does that for bytes accepted long ago.
    fn send_backlog(&mut self) -> io::Result<()> {
        if self.backlog.is_empty() {
            return Ok(());
        }
        while !self.backlog.is_empty() {
            let mut backlog = std::mem::take(&mut self.backlog);
            let written = self.try_write(backlog.as_slices().0);
            if let Ok(Some(n)) = written {
                backlog.drain(..n);
            }
            self.backlog = backlog;
            if written?.is_none() {
                self.show_unsent();
                return Ok(());
            }
        }
        self.show_unsent();
        self.transport.flush()
    }

    fn show_unsent(&self) {
        if let Some(unsent) = &self.unsent {
            unsent.store(self.backlog.len(), Ordering::Relaxed);
        }
    }

    /// Writes `buf` as far as the transport has room and keeps the rest for
    /// later, without waiting.
    fn write_or_keep(&mut self, buf: &[u8]) -> io::Result<()> {
        self.send_backlog()?;
        let mut rest = buf;
        while self.backlog.is_empty() && !rest.is_empty() {
            match self.try_write(rest)? {
                Some(n) => rest = &rest[n..],
                None => break,
            }
        }
        self.backlog.extend(rest);
        self.show_unsent();
        Ok(())
    }

    /// Writes out what earlier writes left behind, waiting for room where
    /// writes wait.
    fn flush(&mut self) -> io::Result<()> {
        loop {
            self.send_backlog()?;
            if self.backlog.is_empty() || self.unsent.is_some() {
                return self.transport.flush();
            }
            self.wait(false, true)?;
        }
    }

    /// Writes out whatever the multiplex buffer holds as far as there is room,
    /// so nothing the peer may be waiting for stays buffered while this side
    /// waits for it (upstream: io.c:805-807).
    ///
    /// The multiplex buffer is left alone while there is a backlog, so what
    /// piles up here is never more than one buffer's worth.
    fn offer_output(&mut self) -> io::Result<()> {
        self.send_backlog()?;
        let Some(mux) = self.mux.clone().filter(|_| self.backlog.is_empty()) else {
            return Ok(());
        };
        // The writer stack borrows the buffer only inside its own writes,
        // and a write never needs input, so the buffer is free here.
        let mut mux = mux.borrow_mut();
        mux.flush(&mut Offer(self))?;
        if !self.backlog.is_empty() {
            mux.owe_flush();
        }
        Ok(())
    }

    /// Writes out what the role left behind when it ended. Input that arrives
    /// meanwhile is thrown away, as nothing reads it any more: a peer that is
    /// itself blocked on a write would otherwise never make room.
    ///
    /// A transport that writes from a thread of its own may still hold bytes when
    /// the backlog is empty. Each one that leaves counts as output, so a peer
    /// that takes them slowly is not given up.
    pub(crate) fn finish_output(core: &SharedCore<'a>) -> io::Result<()> {
        let mut core = core.borrow_mut();
        let mut held = None;
        loop {
            core.send_backlog()?;
            if core.backlog.is_empty() {
                let left = core
                    .transport
                    .finish_writes()
                    .map_err(|error| core.write_error(error))?;
                if left == 0 {
                    return core.transport.flush();
                }
                if held.replace(left).is_some_and(|held| left < held) {
                    core.timeout.mark_output();
                }
            }
            while !core.input.is_empty() {
                let n = core.input.readable().len();
                core.input.consume(n);
            }
            core.wait(false, true)?;
        }
    }

    /// Reads whatever the transport has ready into the input buffer. `Some(0)`
    /// marks end of file; `None` means nothing was ready. `needed` is true
    /// when a read is waiting for this input rather than a write collecting
    /// it (upstream: `flags & PIO_NEED_INPUT` at io.c:999).
    fn fill_input(&mut self, needed: bool) -> io::Result<Option<usize>> {
        let Self {
            input,
            transport,
            timeout,
            ..
        } = self;
        let got = input
            .fill_with(|span| transport.try_read(span))
            .map_err(|error| timeout.or_expired(error))?;
        match got {
            Some(0) => self.in_eof = true,
            Some(n) => self.count_read(n, needed)?,
            None => {}
        }
        Ok(got)
    }

    /// One `perform_io()` pass: waits for output room when `want_output`,
    /// and, once input is buffered, for input whenever the buffer has room
    /// (upstream: io.c:785-845), then reads what arrived. `need_input` says that
    /// a read is waiting for it. Before buffering starts a wait is for one
    /// direction only, as upstream's raw safe_read()/safe_write() are
    /// (io.c:316, io.c:393). A wait that ends with nothing ready checks
    /// `--timeout` (upstream: io.c:934, io.c:341).
    ///
    /// Such a wait queues a keepalive first, but only with `need_input`: a wait
    /// for room can come from inside a write of the multiplex buffer. Upstream
    /// passes the same condition to check_timeout() (io.c:934).
    ///
    /// A wait that ended much later than it should, because this process was
    /// stopped, does not check the time: over `ssh://` and QUIC another thread or
    /// process still has to hand over what has arrived.
    ///
    /// Output that the bandwidth limit holds back waits for its time in place of
    /// room, and the input is still read. upstream: io.c sleep_for_bwlimit()
    /// sleeps in select() without a descriptor; perform_io() then reads input and
    /// checks `got_kill_signal` and `stop_at_utime` before it writes again. Doing
    /// both inside the wait changes neither the rate nor the bytes.
    ///
    /// The wait lasts no longer than the stop time leaves, and the transfer
    /// ends when that time is reached (upstream: io.c perform_io()).
    ///
    /// A requested shutdown ends the wait before it starts and when it
    /// returns, and an interrupted wait counts as an empty one (upstream:
    /// io.c:898-899 and io.c:1067-1068 read `got_kill_signal`; io.c:922-942
    /// treats an interrupted poll like a timeout).
    fn wait(&mut self, need_input: bool, want_output: bool) -> io::Result<()> {
        let owed = self.time_owed().filter(|_| want_output);
        // A signal that has already ended the run makes every poll return at
        // once, so the exit report sleeps out what it owes.
        let sleeps = owed.is_some() && self.closing;
        if !sleeps {
            crate::shared::check_shutdown()?;
        }
        let poll_input = if self.buffering() {
            !self.in_eof && self.input.has_room()
        } else {
            need_input
        };
        let left = self
            .stop_at
            .as_ref()
            .map(|stop_at| stop_at.remaining(self.timeout.now()));
        let bound = [self.timeout.wait_bound(), left, owed]
            .into_iter()
            .flatten()
            .min();
        let began = self.timeout.start_of_wait();
        let waited = match bound {
            Some(period) if owed.is_some() => self.transport.pause(poll_input && !sleeps, period),
            _ => self.transport.wait(poll_input, want_output, bound),
        };
        let ready = match waited {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Default::default(),
            other => other?,
        };
        let late = self.timeout.was_late(began, bound);
        if !sleeps {
            crate::shared::check_shutdown()?;
        }
        if owed.is_none() && !ready.readable && !ready.writable {
            if need_input {
                self.queue_keepalive()?;
            }
            if !late {
                self.timeout.check()?;
            }
        }
        if ready.readable && self.buffering() {
            self.fill_input(need_input)?;
        }
        self.check_stop_time()
    }

    /// Queues a keepalive if one is due, for a side that waits for input. The
    /// read that waits writes it out before it waits again, and that counts as
    /// output. So `--timeout` does not end a side whose peer is silent but still
    /// takes keepalives, such as the receiver of a file whose sender is paused.
    ///
    /// upstream: io.c check_timeout() calls maybe_send_keepalive() before it looks
    /// at the time. There the receiving side sends none before it forks, and
    /// queue_keepalive() none behind output that still waits to leave.
    ///
    /// A run that has failed sends none, unlike upstream's: what is left is the
    /// wait for the peer's exit, and that has to end.
    fn queue_keepalive(&mut self) -> io::Result<()> {
        let sends = self.keepalive_on_read || self.timeout.forked();
        if sends
            && self.buffering()
            && !self.closing
            && self.backlog.is_empty()
            && self.timeout.keepalive_is_due()
            && let Some(mux) = &self.mux
        {
            mux.borrow_mut().queue_keepalive()?;
        }
        Ok(())
    }

    /// Counts and timestamps buffered-mode input; raw reads are neither
    /// (upstream: safe_read() touches neither `stats.total_read` nor
    /// `last_io_in`). A read that `needed` the input may then queue a
    /// keepalive (upstream: io.c:997-1000).
    fn count_read(&mut self, n: usize, needed: bool) -> io::Result<()> {
        if let Some(counter) = &self.read_counter {
            counter.fetch_add(n as u64, Ordering::Relaxed);
            self.timeout.mark_input();
            if needed
                && self.keepalive_on_read
                && let Some(mux) = &self.mux
            {
                mux.borrow_mut().keepalive_after_read()?;
            }
        }
        Ok(())
    }
}

/// The core's own accounted output path, as a sink for the multiplex buffer
/// that takes everything and never waits.
struct Offer<'c, 'a>(&'c mut Core<'a>);

impl Write for Offer<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_or_keep(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.transport.flush()
    }
}

/// The reader stack's bottom: input served from the core.
pub(crate) struct CoreReader<'a>(SharedCore<'a>);

impl<'a> CoreReader<'a> {
    /// A reader over `core`.
    pub(crate) fn new(core: &SharedCore<'a>) -> Self {
        Self(Rc::clone(core))
    }
}

impl Read for CoreReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.borrow_mut().read(buf)
    }
}

/// The writer stack's bottom: output pushed through the core.
pub(crate) struct CoreWriter<'a>(SharedCore<'a>);

impl<'a> CoreWriter<'a> {
    /// A writer over `core`.
    pub(crate) fn new(core: &SharedCore<'a>) -> Self {
        Self(Rc::clone(core))
    }
}

impl Write for CoreWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.borrow_mut().flush()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    use std::time::Duration;

    use fast_io::transport::FdTransport;

    use super::*;

    fn core_over_socket() -> (SharedCore<'static>, UnixStream, Arc<AtomicU64>) {
        let (ours, peer) = UnixStream::pair().unwrap();
        let counter = Arc::new(AtomicU64::new(0));
        let core = Core::new(
            Box::new(FdTransport::socket(ours).unwrap()),
            Vec::new(),
            IoTimeout::new(None, "sender"),
        );
        Core::start_buffering(&core, Arc::clone(&counter));
        (core, peer, counter)
    }

    /// A transport whose output is full until a wait has been made, holding
    /// one pending input message, and recording what each wait asked for.
    struct FullUntilWaited {
        pending_input: Vec<u8>,
        waited: bool,
        waits: Rc<RefCell<Vec<(bool, bool)>>>,
    }

    impl Transport for FullUntilWaited {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            if self.pending_input.is_empty() {
                return Ok(None);
            }
            let n = self.pending_input.len().min(buf.len());
            buf[..n].copy_from_slice(&self.pending_input[..n]);
            self.pending_input.drain(..n);
            Ok(Some(n))
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            Ok(self.waited.then_some(buf.len()))
        }

        fn wait(
            &mut self,
            input: bool,
            output: bool,
            _timeout: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            self.waits.borrow_mut().push((input, output));
            self.waited = true;
            Ok(fast_io::transport::Readiness {
                readable: input && !self.pending_input.is_empty(),
                writable: output,
            })
        }
    }

    /// WHY: this is the point of the core. A write that has to wait for room
    /// must poll the input too and collect what the peer sent, so a peer's
    /// message is already buffered when the write later fails (upstream:
    /// io.c:785-845 arms both directions; io.c:941-985 reads inside the
    /// write wait).
    #[test]
    fn a_waiting_write_polls_and_collects_the_peers_input() {
        let waits = Rc::new(RefCell::new(Vec::new()));
        let counter = Arc::new(AtomicU64::new(0));
        let core = Core::new(
            Box::new(FullUntilWaited {
                pending_input: b"refused".to_vec(),
                waited: false,
                waits: Rc::clone(&waits),
            }),
            Vec::new(),
            IoTimeout::new(None, "sender"),
        );
        Core::start_buffering(&core, Arc::clone(&counter));
        assert_eq!(CoreWriter::new(&core).write(b"data").unwrap(), 4);
        assert_eq!(*waits.borrow(), vec![(true, true)]);
        assert_eq!(
            counter.load(Ordering::Relaxed),
            7,
            "collected during the write"
        );
        let mut got = [0u8; 7];
        CoreReader::new(&core).read_exact(&mut got).unwrap();
        assert_eq!(&got, b"refused");
    }

    /// A peer that is gone: every write fails as the socket reports it.
    #[cfg(unix)]
    struct GonePeer;

    #[cfg(unix)]
    impl Transport for GonePeer {
        fn try_read(&mut self, _: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }

        fn try_write(&mut self, _: &[u8]) -> io::Result<Option<usize>> {
            Err(io::Error::from_raw_os_error(EPIPE))
        }

        fn wait(
            &mut self,
            _: bool,
            _: bool,
            _: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            Ok(fast_io::transport::Readiness::default())
        }
    }

    /// `EPIPE` on every Unix oc builds for.
    #[cfg(unix)]
    const EPIPE: i32 = 32;

    /// WHY: upstream reports a failed write as a `write error` with the
    /// write's own errno (io.c:1031-1037), so the core must say that it was the
    /// write that failed while keeping the transport's kind and errno - a
    /// later classifier cannot tell a write's `ECONNRESET` from a read's.
    #[cfg(unix)]
    #[test]
    fn a_failed_write_is_marked_as_the_writes_own_failure() {
        let core = Core::new(
            Box::new(GonePeer),
            Vec::new(),
            IoTimeout::new(None, "sender"),
        );
        let err = CoreWriter::new(&core).write(b"data").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        let failed = super::super::PeerWriteError::of(&err).expect("marked as the write's failure");
        assert_eq!(failed.raw_os_error(), Some(EPIPE));
    }

    /// A connection that limits its writes by itself and reports the end of the time.
    struct LimitedWrite;

    impl Transport for LimitedWrite {
        fn try_read(&mut self, _: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }

        fn try_write(&mut self, _: &[u8]) -> io::Result<Option<usize>> {
            Err(io::ErrorKind::TimedOut.into())
        }

        fn wait(
            &mut self,
            _: bool,
            _: bool,
            _: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            Ok(fast_io::transport::Readiness::default())
        }
    }

    /// WHY: `quic://` and the sockets of Windows end a write themselves when
    /// `--timeout` is over. As a failed write that would be exit code 10, and the
    /// user would look for a broken network. rsync exits with 30.
    #[test]
    fn a_write_that_ran_into_the_timeout_is_not_marked_as_its_failure() {
        for (secs, failed) in [(Some(3), false), (None, true)] {
            let core = Core::new(
                Box::new(LimitedWrite),
                Vec::new(),
                IoTimeout::new(secs, "sender"),
            );
            let err = CoreWriter::new(&core).write(b"data").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            let marked = super::super::PeerWriteError::of(&err).is_some();
            assert_eq!(marked, failed, "{secs:?}: {err:?}");
        }
    }

    /// A writer stopped by a shutdown signal: the transport ends the write
    /// with the signal's error, as the signal wake does.
    struct SignalledWrite;

    impl Transport for SignalledWrite {
        fn try_read(&mut self, _: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }

        fn try_write(&mut self, _: &[u8]) -> io::Result<Option<usize>> {
            Err(fast_io::signal::shutdown_error())
        }

        fn wait(
            &mut self,
            _: bool,
            _: bool,
            _: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            Ok(fast_io::transport::Readiness::default())
        }
    }

    /// WHY: a signal ends rsync from its handler with code 20 (rsync.c
    /// sig_int()), never as a write error with code 10, so a write the signal
    /// wake ended must still read as the signal's shutdown.
    #[test]
    fn a_write_ended_by_a_shutdown_signal_is_not_marked_as_its_failure() {
        let core = Core::new(
            Box::new(SignalledWrite),
            Vec::new(),
            IoTimeout::new(None, "sender"),
        );
        let err = CoreWriter::new(&core).write(b"data").unwrap_err();
        assert!(crate::shared::is_signal_shutdown(&err), "{err:?}");
        assert!(super::super::PeerWriteError::of(&err).is_none(), "{err:?}");
    }

    /// A peer that never answers: every wait comes back empty after the bound
    /// it was given, which advances the fake clock by that bound.
    struct SilentPeer {
        clock: Rc<std::cell::Cell<Duration>>,
        bounds: Rc<RefCell<Vec<Option<Duration>>>>,
    }

    impl Transport for SilentPeer {
        fn try_read(&mut self, _: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }

        fn try_write(&mut self, _: &[u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }

        fn wait(
            &mut self,
            _: bool,
            _: bool,
            timeout: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            self.bounds.borrow_mut().push(timeout);
            let bound = timeout.expect("--timeout bounds every wait");
            self.clock.set(self.clock.get() + bound);
            Ok(fast_io::transport::Readiness::default())
        }
    }

    /// WHY: `--timeout` must end a connection whose peer went silent, with
    /// upstream's message, on upstream's cadence: waits of ceil(5/2) = 3 s,
    /// the idle clock starting at the first empty one, so the third empty
    /// wait reports 6 idle seconds (upstream: io.c:235-274 check_timeout()).
    /// The error kind is what maps to RERR_TIMEOUT (30).
    #[test]
    fn a_silent_peer_hits_the_io_timeout_in_reads_and_writes() {
        for buffered in [false, true] {
            let offset = Rc::new(std::cell::Cell::new(Duration::ZERO));
            let bounds = Rc::new(RefCell::new(Vec::new()));
            let base = std::time::Instant::now();
            let reading = Rc::clone(&offset);
            let clock: super::super::timeout::Clock = Rc::new(move || base + reading.get());
            let core = Core::new(
                Box::new(SilentPeer {
                    clock: Rc::clone(&offset),
                    bounds: Rc::clone(&bounds),
                }),
                Vec::new(),
                IoTimeout::with_clock(Some(5), "sender", clock),
            );
            if buffered {
                Core::start_buffering(&core, Arc::new(AtomicU64::new(0)));
            }
            let err = if buffered {
                CoreWriter::new(&core).write(b"x").unwrap_err()
            } else {
                CoreReader::new(&core).read(&mut [0u8; 1]).unwrap_err()
            };
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert_eq!(
                err.to_string(),
                "[sender] io timeout after 6 seconds -- exiting"
            );
            assert_eq!(*bounds.borrow(), vec![Some(Duration::from_secs(3)); 3]);
        }
    }

    /// A transport that has taken all output and hands it over in its own time:
    /// one byte leaves in every second wait, on the clock of the test.
    struct SlowHandOver {
        clock: Rc<std::cell::Cell<Duration>>,
        left: usize,
        leaves: bool,
        waits: u32,
    }

    impl Transport for SlowHandOver {
        fn try_read(&mut self, _: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            Ok(Some(buf.len()))
        }

        fn wait(
            &mut self,
            _: bool,
            output: bool,
            timeout: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            assert!(output);
            self.waits += 1;
            let bound = timeout.expect("--timeout bounds every wait");
            self.clock.set(self.clock.get() + bound);
            let leaves = self.leaves && self.waits.is_multiple_of(2);
            self.left -= usize::from(leaves);
            Ok(fast_io::transport::Readiness {
                readable: false,
                writable: leaves,
            })
        }

        fn finish_writes(&mut self) -> io::Result<usize> {
            Ok(self.left)
        }
    }

    /// Finishes the output of a core whose transport still holds five bytes,
    /// with `--timeout=10`. Returns the seconds that took as well.
    fn finish_slowly(leaves: bool) -> (io::Result<()>, u64) {
        let offset = Rc::new(std::cell::Cell::new(Duration::ZERO));
        let base = std::time::Instant::now();
        let reading = Rc::clone(&offset);
        let clock: super::super::timeout::Clock = Rc::new(move || base + reading.get());
        let core = Core::new(
            Box::new(SlowHandOver {
                clock: Rc::clone(&offset),
                left: 5,
                leaves,
                waits: 0,
            }),
            Vec::new(),
            IoTimeout::with_clock(Some(10), "sender", clock),
        );
        Core::start_buffering(&core, Arc::new(AtomicU64::new(0)));
        let result = Core::finish_output(&core);
        (result, offset.get().as_secs())
    }

    /// WHY: a transport that writes from a thread of its own has taken the last
    /// bytes long before the peer has them. The process must not end before, and
    /// a slow peer that still takes them must not run into `--timeout`.
    #[test]
    fn finishing_waits_as_long_as_the_transport_hands_bytes_over() {
        let (result, seconds) = finish_slowly(true);
        result.expect("every byte that leaves counts as output");
        assert_eq!(seconds, 5 * 2 * 5, "five bytes, two waits of 5 s each");
    }

    /// WHY: a peer that takes nothing at the end is as gone as one in the middle.
    #[test]
    fn finishing_ends_by_the_timeout_when_nothing_leaves() {
        let (result, _) = finish_slowly(false);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    /// A peer that sends nothing and takes output while it has room. Every wait
    /// lasts as long as it may, on the clock of the test.
    struct QuietPeer {
        clock: Rc<std::cell::Cell<Duration>>,
        room: bool,
        taken: Rc<RefCell<Vec<u8>>>,
        waits: u32,
    }

    /// The wait of a [`QuietPeer`] that brings input at last, so that a test ends.
    const LAST_WAIT: u32 = 100;

    impl Transport for QuietPeer {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            Ok((self.waits >= LAST_WAIT).then(|| {
                buf[0] = b'x';
                1
            }))
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            if !self.room {
                return Ok(None);
            }
            self.taken.borrow_mut().extend_from_slice(buf);
            Ok(Some(buf.len()))
        }

        fn wait(
            &mut self,
            _: bool,
            _: bool,
            timeout: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            self.waits += 1;
            let bound = timeout.expect("--timeout bounds every wait");
            self.clock.set(self.clock.get() + bound);
            Ok(fast_io::transport::Readiness {
                readable: self.waits >= LAST_WAIT,
                writable: false,
            })
        }
    }

    /// Who waits for the input of a [`QuietPeer`].
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Waiting {
        Sender,
        ReceiverBeforeTheFork,
        ReceiverAfterTheFork,
        AfterAFailure,
    }

    /// One read under `--timeout=secs`: its result and what the peer has taken.
    fn read_from_a_quiet_peer(who: Waiting, secs: u64, room: bool) -> (io::Result<()>, Vec<u8>) {
        let offset = Rc::new(std::cell::Cell::new(Duration::ZERO));
        let base = std::time::Instant::now();
        let reading = Rc::clone(&offset);
        let taken = Rc::new(RefCell::new(Vec::new()));
        let core = Core::new(
            Box::new(QuietPeer {
                clock: offset,
                room,
                taken: Rc::clone(&taken),
                waits: 0,
            }),
            Vec::new(),
            IoTimeout::with_clock(
                Some(secs),
                "Receiver",
                Rc::new(move || base + reading.get()),
            ),
        );
        Core::start_buffering(&core, Arc::new(AtomicU64::new(0)));
        let mux = crate::writer::multiplex::MultiplexWriter::new(CoreWriter::new(&core));
        Core::attach_mux(&core, mux.shared_out());
        if who == Waiting::Sender {
            Core::keepalive_on_read(&core);
        } else {
            Core::keep_output(&core, Arc::new(AtomicUsize::new(0)));
            let point = Arc::new(ForkPoint::default());
            Core::name_timeout_after_fork(&core, Arc::clone(&point));
            if who != Waiting::ReceiverBeforeTheFork {
                point.mark(0);
            }
        }
        if who == Waiting::AfterAFailure {
            Core::begin_exit(&core);
        }
        let read = CoreReader::new(&core).read_exact(&mut [0u8; 1]);
        let taken = taken.borrow().clone();
        (read, taken)
    }

    /// An empty `MSG_DATA` frame.
    const KEEPALIVE: [u8; 4] = [0, 0, 0, 7];

    /// WHY: a user pauses a push with Ctrl-Z and goes on later, or the other side
    /// is busy for longer than `--timeout`. rsync's receiving side sends
    /// keepalives meanwhile and counts them, so the copy finishes. A side that
    /// counts only what the peer sends would end it and lose the file.
    ///
    /// One frame leaves in every half of the timeout, for as long as it takes.
    #[test]
    fn a_silent_peer_that_takes_keepalives_does_not_end_the_wait() {
        for who in [Waiting::Sender, Waiting::ReceiverAfterTheFork] {
            for secs in [2, 5, 60] {
                let (read, taken) = read_from_a_quiet_peer(who, secs, true);
                read.unwrap_or_else(|error| panic!("{who:?} {secs}: {error}"));
                assert_eq!(
                    taken,
                    KEEPALIVE.repeat(LAST_WAIT as usize - 1),
                    "{who:?} {secs}"
                );
            }
        }
    }

    /// WHY: the timeout is what ends a run whose peer is gone. A keepalive counts
    /// only once the connection has taken it, not when it is queued. Before the
    /// fork rsync's receiving side sends none, and a run that has failed only
    /// waits for the peer's exit. `--timeout=1` leaves no time for a keepalive.
    #[test]
    fn a_wait_without_a_keepalive_taken_ends_at_the_timeout() {
        for (who, secs, room) in [
            (Waiting::Sender, 5, false),
            (Waiting::ReceiverAfterTheFork, 5, false),
            (Waiting::ReceiverBeforeTheFork, 5, true),
            (Waiting::AfterAFailure, 5, true),
            (Waiting::Sender, 1, true),
            (Waiting::ReceiverAfterTheFork, 1, true),
        ] {
            let (read, _) = read_from_a_quiet_peer(who, secs, room);
            let error = read.expect_err("only the timeout ends this wait");
            assert_eq!(
                error.kind(),
                io::ErrorKind::TimedOut,
                "{who:?} {secs}: {error}"
            );
        }
    }

    /// A peer whose data another thread hands over. This process is stopped for
    /// `stop` in its first wait, and the data is there after `waits` waits.
    struct HandedOver {
        clock: Rc<std::cell::Cell<Duration>>,
        stop: Duration,
        waits: u32,
    }

    impl Transport for HandedOver {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            Ok((self.waits == 0).then(|| {
                buf[0] = b'x';
                1
            }))
        }

        fn try_write(&mut self, _: &[u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }

        fn wait(
            &mut self,
            _: bool,
            _: bool,
            timeout: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            let bound = timeout.expect("--timeout bounds every wait");
            let took = bound.max(std::mem::take(&mut self.stop));
            self.clock.set(self.clock.get() + took);
            self.waits -= 1;
            Ok(fast_io::transport::Readiness {
                readable: self.waits == 0,
                writable: false,
            })
        }
    }

    /// WHY: over `ssh://` and QUIC a thread or process of our own hands the peer's
    /// data over. After a stop it may run later than the transfer, which then
    /// finds nothing and a clock far beyond `--timeout`. The copy must go on: the
    /// data is there a moment later. A peer that is silent after that is gone.
    #[test]
    fn the_first_wait_after_a_stop_does_not_judge_the_time() {
        for (waits, goes_on) in [(2, true), (3, false)] {
            let offset = Rc::new(std::cell::Cell::new(Duration::ZERO));
            let base = std::time::Instant::now();
            let reading = Rc::clone(&offset);
            let mut timeout =
                IoTimeout::with_clock(Some(5), "sender", Rc::new(move || base + reading.get()));
            timeout.mark_input();
            let core = Core::new(
                Box::new(HandedOver {
                    clock: offset,
                    stop: Duration::from_secs(20),
                    waits,
                }),
                Vec::new(),
                timeout,
            );
            Core::start_buffering(&core, Arc::new(AtomicU64::new(0)));

            let read = CoreReader::new(&core).read_exact(&mut [0u8; 1]);

            match read {
                Ok(()) => assert!(goes_on, "{waits} waits"),
                Err(error) => {
                    assert!(!goes_on, "{waits} waits: {error}");
                    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
                }
            }
        }
    }

    /// A peer that writes `tail` and closes while this process is stopped for
    /// `took` in its only wait.
    struct GoneInAStop {
        clock: Rc<std::cell::Cell<Duration>>,
        took: Duration,
        tail: &'static [u8],
    }

    impl Transport for GoneInAStop {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            if !self.took.is_zero() {
                return Ok(None);
            }
            self.tail.read(buf).map(Some)
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            Ok(Some(buf.len()))
        }

        fn wait(
            &mut self,
            _: bool,
            _: bool,
            _: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            self.clock
                .set(self.clock.get() + std::mem::take(&mut self.took));
            Ok(fast_io::transport::Readiness {
                readable: true,
                writable: false,
            })
        }
    }

    /// WHY: rsync's receiving side that was stopped for longer than `--timeout`
    /// exits 30, and a script may look for that. Ours finds that the sender has
    /// gone, which is exit 12. The sending side of rsync reports the lost
    /// connection as well, and so does a receiving side before the fork or one
    /// that was not stopped. What arrived before the end is still read, and an
    /// error that is not the connection's keeps its own name.
    #[test]
    fn a_connection_lost_in_a_stop_is_a_timeout_on_the_receiving_side() {
        use io::ErrorKind::{ConnectionReset, InvalidData, TimedOut, UnexpectedEof};
        let long = Duration::from_secs(20);
        let short = Duration::from_secs(1);
        for (forked, took, fails, named) in [
            (Some(true), long, UnexpectedEof, TimedOut),
            (Some(true), long, ConnectionReset, TimedOut),
            (Some(true), long, InvalidData, InvalidData),
            (Some(true), short, UnexpectedEof, UnexpectedEof),
            (Some(false), long, UnexpectedEof, UnexpectedEof),
            (None, long, UnexpectedEof, UnexpectedEof),
        ] {
            let offset = Rc::new(std::cell::Cell::new(Duration::ZERO));
            let base = std::time::Instant::now();
            let reading = Rc::clone(&offset);
            let clock: super::super::timeout::Clock = Rc::new(move || base + reading.get());
            let core = Core::new(
                Box::new(GoneInAStop {
                    clock: offset,
                    took,
                    tail: b"tail",
                }),
                Vec::new(),
                IoTimeout::with_clock(Some(5), "Receiver", clock),
            );
            Core::start_buffering(&core, Arc::new(AtomicU64::new(0)));
            if let Some(forked) = forked {
                let point = Arc::new(ForkPoint::default());
                Core::name_timeout_after_fork(&core, Arc::clone(&point));
                if forked {
                    point.mark(0);
                }
            }
            let mut got = Vec::new();
            CoreReader::new(&core).read_to_end(&mut got).unwrap();
            assert_eq!(got, b"tail");

            let error = Core::name_stop(&core, fails.into());

            assert_eq!(error.kind(), named, "{forked:?} {took:?} {fails:?}");
            if named == TimedOut {
                assert_eq!(
                    error.to_string(),
                    "[generator] io timeout after 20 seconds -- exiting"
                );
            }
        }
    }

    /// WHY: a read waits for input and returns it, and a peer that closes is
    /// end of file - the same answers the blocking stack gave.
    #[test]
    fn reads_wait_for_input_and_report_eof() {
        let (core, mut peer, counter) = core_over_socket();
        let mut reader = CoreReader::new(&core);
        let sender = std::thread::spawn(move || {
            peer.write_all(b"late").unwrap();
        });
        let mut got = [0u8; 4];
        reader.read_exact(&mut got).unwrap();
        sender.join().unwrap();
        assert_eq!(&got, b"late");
        assert_eq!(reader.read(&mut got).unwrap(), 0);
        assert_eq!(counter.load(Ordering::Relaxed), 4);
    }
    /// A core over a socket with the multiplex output attached and counted,
    /// and the writer that fills that output.
    fn core_with_mux() -> (
        SharedCore<'static>,
        UnixStream,
        Arc<AtomicU64>,
        crate::writer::multiplex::MultiplexWriter<CoreWriter<'static>>,
    ) {
        let (core, peer, _) = core_over_socket();
        let written = Arc::new(AtomicU64::new(0));
        Core::start_output_accounting(&core, Arc::clone(&written), None);
        let mux = crate::writer::multiplex::MultiplexWriter::new(CoreWriter::new(&core));
        Core::attach_mux(&core, mux.shared_out());
        (core, peer, written, mux)
    }

    /// What the peer can read right now, without waiting.
    fn peer_ready(peer: &mut UnixStream) -> Vec<u8> {
        peer.set_nonblocking(true).unwrap();
        let mut got = vec![0u8; 64];
        let n = match peer.read(&mut got) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            Err(e) => panic!("peer read: {e}"),
        };
        peer.set_nonblocking(false).unwrap();
        got.truncate(n);
        got
    }

    /// WHY: upstream's sender queues an empty `MSG_DATA` after a read that
    /// needed input while `last_io_out` is still 0 (io.c:116, io.c:997-1000,
    /// io.c:1771-1773), so with `--timeout` its first frame is that keepalive;
    /// a core whose role does not read that way queues nothing.
    #[test]
    fn a_senders_first_read_queues_the_keepalive_ahead_of_its_output() {
        for sender in [true, false] {
            let (core, mut peer, _, mut mux) = core_with_mux();
            mux.set_allowed_lull(Some(Duration::from_secs(3600)));
            if sender {
                Core::keepalive_on_read(&core);
            }
            peer.write_all(b"x").unwrap();
            let mut one = [0u8; 1];
            CoreReader::new(&core).read_exact(&mut one).unwrap();
            mux.write_all(b"ab").unwrap();
            mux.flush().unwrap();

            let expected: &[u8] = if sender {
                b"\x00\x00\x00\x07\x02\x00\x00\x07ab"
            } else {
                b"\x02\x00\x00\x07ab"
            };
            assert_eq!(peer_ready(&mut peer), expected, "sender={sender}");
        }
    }

    /// WHY: upstream writes `iobuf.out` whenever perform_io() is about to
    /// wait for input (io.c:805-807), so the peer has everything this side
    /// buffered before this side waits on the peer. That drain is the only
    /// flush the sender's per-file loop gets, and the bytes it writes are
    /// counted as `stats.total_written` (io.c:1047).
    #[test]
    fn a_read_that_needs_the_transport_writes_the_buffered_frame_first() {
        let (core, mut peer, written, mut mux) = core_with_mux();
        mux.write_all(b"abc").unwrap();
        assert!(peer_ready(&mut peer).is_empty(), "still buffered");

        peer.write_all(b"x").unwrap();
        let mut one = [0u8; 1];
        CoreReader::new(&core).read_exact(&mut one).unwrap();

        assert_eq!(peer_ready(&mut peer), b"\x03\x00\x00\x07abc");
        assert_eq!(written.load(Ordering::Relaxed), 7);
    }

    /// The directions of each wait: input, output.
    type Waits = Rc<RefCell<Vec<(bool, bool)>>>;

    /// The core of a [`FullUntilWaited`] transport holding `pending_input`, with
    /// `abc` in the multiplex buffer, and the waits it made.
    fn full_core_with_output(
        pending_input: &[u8],
    ) -> (
        SharedCore<'static>,
        crate::writer::multiplex::MultiplexWriter<CoreWriter<'static>>,
        Waits,
    ) {
        let waits = Rc::new(RefCell::new(Vec::new()));
        let core = Core::new(
            Box::new(FullUntilWaited {
                pending_input: pending_input.to_vec(),
                waited: false,
                waits: Rc::clone(&waits),
            }),
            Vec::new(),
            IoTimeout::new(None, "sender"),
        );
        Core::start_buffering(&core, Arc::new(AtomicU64::new(0)));
        let mut mux = crate::writer::multiplex::MultiplexWriter::new(CoreWriter::new(&core));
        Core::attach_mux(&core, mux.shared_out());
        mux.write_all(b"abc").unwrap();
        (core, mux, waits)
    }

    /// WHY: a peer that already sent its next request and now waits for this
    /// side's reply makes no room for output, so a read must take the input that
    /// is there and never wait for that room first.
    #[test]
    fn a_read_takes_ready_input_although_the_output_is_full() {
        let (core, _mux, waits) = full_core_with_output(b"req");

        let mut got = [0u8; 3];
        CoreReader::new(&core).read_exact(&mut got).unwrap();

        assert_eq!(&got, b"req");
        assert!(waits.borrow().is_empty(), "nothing to wait for");
    }

    /// WHY: what a read could not write must still leave ahead of everything
    /// written later, and a flush that has nothing new must send it, or the peer
    /// waits for it for ever.
    #[test]
    fn output_a_read_left_behind_leaves_with_the_next_flush() {
        let (core, mut mux, waits) = full_core_with_output(b"req");
        let written = Arc::new(AtomicU64::new(0));
        Core::start_output_accounting(&core, Arc::clone(&written), None);
        CoreReader::new(&core).read_exact(&mut [0u8; 3]).unwrap();
        assert_eq!(written.load(Ordering::Relaxed), 0, "there was no room");

        mux.flush().unwrap();

        assert_eq!(*waits.borrow(), vec![(true, true)], "one wait, for room");
        assert_eq!(written.load(Ordering::Relaxed), 7, "the whole frame");
    }

    /// A peer that makes no room before the `owes` bytes it is writing are taken,
    /// and that answers with one byte once it has something to answer. It closes
    /// the connection on a wait that leaves it stuck, so that a test ends.
    struct BusyPeer {
        owes: usize,
        room: bool,
        gone: bool,
        taken: Rc<RefCell<Vec<u8>>>,
    }

    impl Transport for BusyPeer {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            if self.gone {
                return Ok(Some(0));
            }
            if self.owes > 0 {
                let n = self.owes.min(buf.len());
                self.owes -= n;
                return Ok(Some(n));
            }
            Ok((!self.taken.borrow().is_empty()).then_some(1))
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            if self.gone {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if !self.room {
                return Ok(None);
            }
            self.taken.borrow_mut().extend_from_slice(buf);
            Ok(Some(buf.len()))
        }

        fn wait(
            &mut self,
            input: bool,
            output: bool,
            _: Option<Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            let writes = self.owes > 0;
            self.gone = if writes { !input } else { !output };
            self.room = !writes;
            Ok(fast_io::transport::Readiness {
                readable: input && (writes || self.gone),
                writable: output && (!writes || self.gone),
            })
        }
    }

    /// The core of a [`BusyPeer`] that `owes` bytes, with `abc` in the multiplex
    /// buffer, and what the peer has taken.
    fn core_of_busy_peer(
        owes: usize,
    ) -> (
        SharedCore<'static>,
        crate::writer::multiplex::MultiplexWriter<CoreWriter<'static>>,
        Rc<RefCell<Vec<u8>>>,
    ) {
        let taken = Rc::new(RefCell::new(Vec::new()));
        let core = Core::new(
            Box::new(BusyPeer {
                owes,
                room: false,
                gone: false,
                taken: Rc::clone(&taken),
            }),
            Vec::new(),
            IoTimeout::new(None, "sender"),
        );
        Core::start_buffering(&core, Arc::new(AtomicU64::new(0)));
        let mut mux = crate::writer::multiplex::MultiplexWriter::new(CoreWriter::new(&core));
        Core::attach_mux(&core, mux.shared_out());
        mux.write_all(b"abc").unwrap();
        (core, mux, taken)
    }

    /// WHY: the peer answers only once it has read the request that did not fit,
    /// so the wait for its answer must also watch for room and use it.
    #[test]
    fn a_read_that_waits_sends_pending_output_when_there_is_room() {
        let (core, _mux, taken) = core_of_busy_peer(0);

        let answered = CoreReader::new(&core).read(&mut [0u8; 1]).unwrap();

        assert_eq!(answered, 1, "the peer closed instead of answering");
        assert_eq!(*taken.borrow(), b"\x03\x00\x00\x07abc");
    }

    /// WHY: the thread that writes the requests is the one that reads the file
    /// data. If it waited for room while the peer waits for that data to be read,
    /// neither would go on, so its writes never wait; and it must see how much is
    /// kept, or its requests would fill the memory.
    #[test]
    fn a_receivers_writes_and_flushes_never_wait() {
        let (core, mut mux, waits) = full_core_with_output(b"data");
        let unsent = Arc::new(AtomicUsize::new(0));
        Core::keep_output(&core, Arc::clone(&unsent));

        mux.flush().unwrap();
        mux.write_all(&vec![1u8; 100_000]).unwrap();
        mux.flush().unwrap();

        assert!(waits.borrow().is_empty());
        assert_eq!(unsent.load(Ordering::Relaxed), 7 + 4 + 100_000);
        let mut got = [0u8; 4];
        CoreReader::new(&core).read_exact(&mut got).unwrap();
        assert_eq!(&got, b"data", "the input is still read");

        Core::finish_output(&core).unwrap();
        assert_eq!(unsent.load(Ordering::Relaxed), 0);
        assert_eq!(waits.borrow().len(), 1, "only the end waits for room");
    }

    /// WHY: a peer that is blocked writing more than the input buffer holds makes
    /// no room for the last output until its input is taken, and after the role
    /// has ended nobody reads it.
    #[test]
    fn the_last_output_leaves_although_the_peer_is_blocked_on_its_own() {
        let (core, _mux, taken) = core_of_busy_peer(3 * IN_BUFFER_SIZE);
        CoreReader::new(&core).read_exact(&mut [0u8; 1]).unwrap();

        Core::finish_output(&core).expect("the peer makes room once its data is taken");

        assert_eq!(*taken.borrow(), b"\x03\x00\x00\x07abc");
    }

    /// WHY: a read the input buffer can already satisfy never reaches
    /// perform_io() (io.c:764-766), so it must not write anything: the next
    /// bytes still join the same frame, as they do upstream.
    #[test]
    fn a_read_served_from_the_input_buffer_leaves_the_output_buffered() {
        let (core, mut peer, _, mut mux) = core_with_mux();
        peer.write_all(b"xy").unwrap();
        let mut reader = CoreReader::new(&core);
        let mut one = [0u8; 1];
        reader.read_exact(&mut one).unwrap();

        mux.write_all(b"abc").unwrap();
        reader.read_exact(&mut one).unwrap();

        assert!(peer_ready(&mut peer).is_empty(), "nothing written");
    }

    /// WHY: perform_io() reads a readable descriptor before it writes a
    /// writable one (io.c:941-985, io.c:1018), so a peer that has gone is
    /// reported as the end of its input, the way upstream reports it
    /// (whine_about_eof), not as a write error.
    #[test]
    fn a_peer_that_has_gone_reads_as_end_of_input_not_as_a_write_error() {
        let (core, peer, _, mut mux) = core_with_mux();
        mux.write_all(b"abc").unwrap();
        drop(peer);

        let mut one = [0u8; 1];
        assert_eq!(CoreReader::new(&core).read(&mut one).unwrap(), 0);
    }

    /// WHY: `--bwlimit` paces every byte the transport takes and caps each
    /// write at `bwlimit_writemax` (io.c:1022, io.c:1050), and every byte is
    /// counted (io.c:1047) - including the ones the input wait drains.
    #[test]
    fn output_accounting_clamps_counts_and_paces_each_write() {
        let (core, mut peer, _) = core_over_socket();
        let written = Arc::new(AtomicU64::new(0));
        let limiter =
            bandwidth::BandwidthLimiter::new(std::num::NonZeroU64::new(8 * 1024).unwrap());
        let max = limiter.write_max_bytes();
        Core::start_output_accounting(&core, Arc::clone(&written), Some(limiter));

        let payload = vec![7u8; max + 10];
        let n = CoreWriter::new(&core).write(&payload).unwrap();

        assert_eq!(n, max, "one write is capped at bwlimit_writemax");
        assert_eq!(written.load(Ordering::Relaxed), max as u64);
        let mut got = vec![0u8; max];
        peer.read_exact(&mut got).unwrap();
    }
}

#[cfg(test)]
mod stream_tests {
    use std::io::{self, Read};

    use fast_io::transport::BlockingStreams;

    use super::*;

    /// A reader that yields one byte per call, so the core's buffering is the
    /// only thing between the caller and a byte-at-a-time descriptor.
    struct Dribble<'a>(&'a [u8]);

    impl Read for Dribble<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() || out.is_empty() {
                return Ok(0);
            }
            out[0] = self.0[0];
            self.0 = &self.0[1..];
            Ok(1)
        }
    }

    fn core_over<'a>(source: impl Read + 'a) -> (SharedCore<'a>, Arc<AtomicU64>) {
        let counter = Arc::new(AtomicU64::new(0));
        let core = Core::new(
            Box::new(BlockingStreams::new(source, Vec::new())),
            Vec::new(),
            IoTimeout::new(None, "sender"),
        );
        Core::start_buffering(&core, Arc::clone(&counter));
        (core, counter)
    }

    /// WHY: however the descriptor fragments the stream, the reader stack
    /// must see it unchanged, and the read counter must count every byte
    /// exactly once (upstream: io.c:1002 `stats.total_read += n`).
    #[test]
    fn a_fragmented_stream_is_delivered_unchanged_and_counted_once() {
        let source: Vec<u8> = (0..70_000u32).map(|i| (i * 3) as u8).collect();
        let (core, counter) = core_over(Dribble(&source));
        let mut got = Vec::new();
        CoreReader::new(&core).read_to_end(&mut got).unwrap();
        assert_eq!(got, source);
        assert_eq!(counter.load(Ordering::Relaxed), source.len() as u64);
    }

    /// WHY: a request at least as large as iobuf.in bypasses staging, so a
    /// big read costs one transport read, not one per buffer refill.
    #[test]
    fn a_large_request_reads_straight_from_the_transport() {
        let source: Vec<u8> = (0..IN_BUFFER_SIZE as u32).map(|i| i as u8).collect();
        let (core, _) = core_over(&source[..]);
        let mut out = vec![0u8; IN_BUFFER_SIZE];
        assert_eq!(
            CoreReader::new(&core).read(&mut out).unwrap(),
            IN_BUFFER_SIZE
        );
        assert_eq!(out, source);
    }

    /// WHY: protocol setup reads exactly what it parses and is not counted,
    /// as upstream's pre-buffering read_buf() is (io.c:2292-2296); bytes a
    /// handshake reader buffered come first, and once buffering starts the
    /// remainder counts as read.
    #[test]
    fn raw_mode_serves_the_handshake_leftovers_first_then_buffers_and_counts() {
        let counter = Arc::new(AtomicU64::new(0));
        let core = Core::new(
            Box::new(BlockingStreams::new(&b"tail"[..], Vec::new())),
            b"head".to_vec(),
            IoTimeout::new(None, "sender"),
        );
        let mut reader = CoreReader::new(&core);
        let mut two = [0u8; 2];
        reader.read_exact(&mut two).unwrap();
        assert_eq!(&two, b"he", "leftovers come before the transport");
        Core::start_buffering(&core, Arc::clone(&counter));
        assert_eq!(counter.load(Ordering::Relaxed), 2, "unread leftovers count");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"adtail");
        assert_eq!(counter.load(Ordering::Relaxed), 6);
    }

    /// A transport that is never writable, whose waits first report an
    /// interruption and then output room, and which can request a shutdown
    /// from inside a wait the way a signal handler would.
    struct InterruptedWait {
        waits: u32,
        shutdown_in_wait: bool,
    }

    impl Transport for InterruptedWait {
        fn try_read(&mut self, _: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            Ok((self.waits > 1).then_some(buf.len()))
        }

        fn wait(
            &mut self,
            _: bool,
            output: bool,
            _: Option<std::time::Duration>,
        ) -> io::Result<fast_io::transport::Readiness> {
            self.waits += 1;
            if self.waits == 1 {
                if self.shutdown_in_wait {
                    fast_io::signal::mark_shutdown();
                }
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(fast_io::transport::Readiness {
                readable: false,
                writable: output,
            })
        }
    }

    fn write_through(shutdown_in_wait: bool) -> io::Result<usize> {
        fast_io::signal::reset_shutdown_for_testing();
        let core = Core::new(
            Box::new(InterruptedWait {
                waits: 0,
                shutdown_in_wait,
            }),
            Vec::new(),
            IoTimeout::new(None, "sender"),
        );
        Core::start_buffering(&core, Arc::new(AtomicU64::new(0)));
        let result = CoreWriter::new(&core).write(b"data");
        fast_io::signal::reset_shutdown_for_testing();
        result
    }

    /// Task 757: a signal that requests a shutdown while the core waits for
    /// output room ends the write with the shutdown error (graded 20), not
    /// with `Interrupted`, which every `write_all` above would retry
    /// (upstream: io.c:1067-1068 reads `got_kill_signal` after the wait).
    #[test]
    fn a_shutdown_during_a_wait_ends_the_write_with_the_shutdown_error() {
        let err = write_through(true).unwrap_err();
        assert!(crate::shared::is_signal_shutdown(&err), "{err}");
    }

    /// The control: an interrupted wait with no shutdown requested is an
    /// empty one, and the write carries on (upstream: io.c:922-942).
    #[test]
    fn an_interrupted_wait_without_a_shutdown_is_an_empty_wait() {
        assert_eq!(write_through(false).unwrap(), 4);
    }
}

/// The waits of a paced or stopped connection, on a clock the transport moves.
#[cfg(test)]
mod pause_tests {
    use std::cell::Cell;
    use std::num::NonZeroU64;
    use std::time::Duration;

    use fast_io::transport::Readiness;

    use super::*;
    use crate::shared::{is_signal_shutdown, is_stop_time_reached};

    /// At 8 KiB/s one write takes 1 KiB, an eighth of a second's data.
    const RATE: u64 = 8 * 1024;
    const PIECE: usize = 1024;
    const PIECE_TIME: Duration = Duration::from_millis(125);

    /// What a [`Peer`] was asked to do.
    #[derive(Default)]
    struct Log {
        /// Each pause: whether it watched the input, and for how long.
        pauses: Vec<(bool, Duration)>,
        /// The bound of each wait.
        waits: Vec<Option<Duration>>,
        written: usize,
    }

    /// A peer whose time passes only while this side waits for it.
    struct Peer {
        clock: Rc<Cell<Duration>>,
        log: Rc<RefCell<Log>>,
        /// Input that arrives at `input_at`.
        input: Vec<u8>,
        input_at: Duration,
        polled: bool,
        writable: bool,
        shutdown_in_pause: bool,
        /// A signal ends the next pause after 10 ms.
        interrupted: bool,
    }

    impl Peer {
        fn pass(&self, time: Duration) {
            self.clock.set(self.clock.get() + time);
        }
    }

    impl Transport for Peer {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            if self.input.is_empty() || self.clock.get() < self.input_at {
                return Ok(None);
            }
            let n = self.input.len().min(buf.len());
            buf[..n].copy_from_slice(&self.input[..n]);
            self.input.drain(..n);
            Ok(Some(n))
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            if !self.writable {
                return Ok(None);
            }
            self.log.borrow_mut().written += buf.len();
            Ok(Some(buf.len()))
        }

        fn wait(&mut self, _: bool, _: bool, timeout: Option<Duration>) -> io::Result<Readiness> {
            self.log.borrow_mut().waits.push(timeout);
            self.pass(timeout.expect("the stop time bounds the wait"));
            Ok(Readiness::default())
        }

        fn pause(&mut self, input: bool, period: Duration) -> io::Result<Readiness> {
            self.log.borrow_mut().pauses.push((input, period));
            if self.shutdown_in_pause {
                fast_io::signal::mark_shutdown();
            }
            if std::mem::take(&mut self.interrupted) {
                self.pass(Duration::from_millis(10));
                return Err(io::ErrorKind::Interrupted.into());
            }
            let until_input = self.input_at.saturating_sub(self.clock.get());
            if input && self.polled && !self.input.is_empty() && until_input < period {
                self.pass(until_input);
                return Ok(Readiness {
                    readable: true,
                    writable: false,
                });
            }
            self.pass(period);
            Ok(Readiness::default())
        }

        fn can_poll(&self) -> bool {
            self.polled
        }
    }

    struct Fixture {
        core: SharedCore<'static>,
        log: Rc<RefCell<Log>>,
        read: Arc<AtomicU64>,
        start: Instant,
    }

    /// A paced core over a [`Peer`] that `adjust` prepares.
    fn paced(adjust: impl FnOnce(&mut Peer)) -> Fixture {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let log = Rc::new(RefCell::new(Log::default()));
        let mut peer = Peer {
            clock: Rc::clone(&clock),
            log: Rc::clone(&log),
            input: Vec::new(),
            input_at: Duration::from_millis(10),
            polled: true,
            writable: true,
            shutdown_in_pause: false,
            interrupted: false,
        };
        adjust(&mut peer);
        let start = Instant::now();
        let core = Core::new(
            Box::new(peer),
            Vec::new(),
            IoTimeout::with_clock(None, "sender", Rc::new(move || start + clock.get())),
        );
        let read = Arc::new(AtomicU64::new(0));
        Core::start_buffering(&core, Arc::clone(&read));
        Core::start_output_accounting(
            &core,
            Arc::new(AtomicU64::new(0)),
            NonZeroU64::new(RATE).map(BandwidthLimiter::new),
        );
        Fixture {
            core,
            log,
            read,
            start,
        }
    }

    /// WHY: a paced sender drains 64 KiB in many small writes. If it does not
    /// read meanwhile, the peer's messages wait until the last one. The input
    /// is taken inside the pause, and the pause still lasts what the write
    /// owes, so the rate stays the same.
    #[test]
    fn the_pause_of_a_paced_write_collects_the_peers_input() {
        let f = paced(|peer| peer.input = b"message".to_vec());
        let mut writer = CoreWriter::new(&f.core);

        assert_eq!(writer.write(&[0; 4 * PIECE]).unwrap(), PIECE);
        assert!(f.log.borrow().pauses.is_empty(), "nothing to wait for yet");
        assert_eq!(writer.write(&[0; 4 * PIECE]).unwrap(), PIECE);

        let rest = PIECE_TIME.saturating_sub(Duration::from_millis(10));
        assert_eq!(f.log.borrow().pauses, [(true, PIECE_TIME), (true, rest)]);
        assert_eq!(f.read.load(Ordering::Relaxed), 7);
    }

    /// WHY: a signal such as SIGCHLD ends a poll early. The next piece must still
    /// wait for the rest of its time, and the peer be heard meanwhile.
    #[test]
    fn a_signal_that_asks_for_no_shutdown_does_not_shorten_a_pause() {
        let f = paced(|peer| peer.interrupted = true);
        let mut writer = CoreWriter::new(&f.core);

        writer.write_all(&[0; 2 * PIECE]).unwrap();

        let rest = PIECE_TIME.saturating_sub(Duration::from_millis(10));
        assert_eq!(f.log.borrow().pauses, [(true, PIECE_TIME), (true, rest)]);
        assert_eq!(f.log.borrow().written, 2 * PIECE);
    }

    /// WHY: with a low `--bwlimit` one file can take hours, so `--stop-after`
    /// has to end the transfer inside it, at that time and with exit code 30.
    /// No byte of the refused write may have gone out.
    /// upstream: io.c perform_io(), the check of `stop_at_utime`.
    #[test]
    fn the_stop_time_ends_a_pause_between_two_writes_of_a_file() {
        let f = paced(|_| {});
        let stop = Duration::from_millis(50);
        Core::stop_at(&f.core, Some(TransferDeadline::at(f.start + stop)));
        let mut writer = CoreWriter::new(&f.core);

        writer.write_all(&[0; PIECE]).unwrap();
        let err = writer.write(&[0; PIECE]).unwrap_err();

        assert!(is_stop_time_reached(&err), "{err:?}");
        assert_eq!(crate::error::rerr_for_io_error(&err), 30);
        assert_eq!(f.log.borrow().pauses, [(true, stop)], "no longer than that");
        assert_eq!(f.log.borrow().written, PIECE);
    }

    /// WHY: a transfer that never pauses - no `--bwlimit`, or a pull - stops
    /// at the time as well, whether it writes, reads or waits for a silent
    /// peer.
    #[test]
    fn the_stop_time_ends_writes_reads_and_waits() {
        let f = paced(|_| {});
        Core::stop_at(&f.core, Some(TransferDeadline::at(f.start)));
        let err = CoreWriter::new(&f.core).write(b"data").unwrap_err();
        assert!(is_stop_time_reached(&err), "write: {err:?}");
        assert_eq!(f.log.borrow().written, 0);

        for size in [1, IN_BUFFER_SIZE] {
            let f = paced(|peer| {
                peer.input = b"data".to_vec();
                peer.input_at = Duration::ZERO;
            });
            Core::stop_at(&f.core, Some(TransferDeadline::at(f.start)));
            let err = CoreReader::new(&f.core)
                .read(&mut vec![0; size])
                .unwrap_err();
            assert!(is_stop_time_reached(&err), "read of {size}: {err:?}");
        }

        let f = paced(|peer| peer.writable = false);
        let stop = Duration::from_millis(50);
        Core::stop_at(&f.core, Some(TransferDeadline::at(f.start + stop)));
        let err = CoreWriter::new(&f.core).write(b"data").unwrap_err();
        assert!(is_stop_time_reached(&err), "wait: {err:?}");
        assert_eq!(f.log.borrow().waits, [Some(stop)]);
    }

    /// WHY: 64 KiB of buffered output take a minute at 1 KiB/s. A signal must
    /// not wait for that, but the report that follows it - the rest of a frame,
    /// then the exit code - still has to reach the peer.
    /// upstream: io.c perform_io() checks `got_kill_signal` once per write;
    /// handle_kill_signal() clears it before exit_cleanup() flushes.
    #[test]
    fn a_signal_ends_a_pause_and_the_exit_report_still_goes_out() {
        struct ClearSignal;
        impl Drop for ClearSignal {
            fn drop(&mut self) {
                fast_io::signal::reset_shutdown_for_testing();
            }
        }
        fast_io::signal::reset_shutdown_for_testing();
        let _clear = ClearSignal;

        // The signal also ends the poll of the pause, as in a real run.
        let f = paced(|peer| {
            peer.shutdown_in_pause = true;
            peer.interrupted = true;
        });
        let mut writer = CoreWriter::new(&f.core);
        writer.write_all(&[0; PIECE]).unwrap();
        let err = writer.write(&[0; PIECE]).unwrap_err();
        assert!(is_signal_shutdown(&err), "{err:?}");
        assert_eq!(f.log.borrow().written, PIECE);

        Core::begin_exit(&f.core);
        writer.write_all(&[0; 2 * PIECE]).unwrap();
        assert_eq!(f.log.borrow().written, 3 * PIECE);
        let last = f.log.borrow().pauses.last().copied();
        assert_eq!(last, Some((false, PIECE_TIME)), "still paced");
    }

    /// [`paced`] for the receiving side, with the first of four pieces written.
    fn paced_receiver(adjust: impl FnOnce(&mut Peer)) -> (Fixture, Arc<AtomicUsize>) {
        let f = paced(adjust);
        let unsent = Arc::new(AtomicUsize::new(0));
        Core::keep_output(&f.core, Arc::clone(&unsent));
        CoreWriter::new(&f.core).write_all(&[0; 4 * PIECE]).unwrap();
        assert!(f.log.borrow().pauses.is_empty(), "a write never waits");
        assert_eq!(f.log.borrow().written, PIECE);
        assert_eq!(unsent.load(Ordering::Relaxed), 3 * PIECE);
        (f, unsent)
    }

    /// WHY: in rsync a process of its own waits for the limit while the receiver
    /// reads. Here one thread does both, so file data that is there must be read
    /// at once, however long the requests still have to wait, or a pull with many
    /// checksums would take the time of both directions one after the other.
    /// upstream: main.c do_recv()
    #[test]
    fn requests_held_back_by_the_limit_do_not_hold_up_the_file_data() {
        let data = vec![7; 3 * IN_BUFFER_SIZE];
        let (f, _) = paced_receiver(|peer| {
            peer.input = vec![7; 3 * IN_BUFFER_SIZE];
            peer.input_at = Duration::ZERO;
        });

        let mut got = vec![0; data.len()];
        CoreReader::new(&f.core).read_exact(&mut got).unwrap();

        assert_eq!(got, data);
        assert!(f.log.borrow().pauses.is_empty(), "nothing waited");
        assert_eq!(f.log.borrow().written, PIECE);
    }

    /// WHY: the requests must still go out at the full rate that the limit allows
    /// while this side waits for file data, or the sender would run out of work.
    #[test]
    fn a_wait_for_file_data_sends_the_requests_at_the_limit() {
        let (f, unsent) = paced_receiver(|peer| {
            peer.input = b"answer".to_vec();
            peer.input_at = Duration::from_millis(300);
        });

        let mut got = [0; 6];
        CoreReader::new(&f.core).read_exact(&mut got).unwrap();

        assert_eq!(&got, b"answer");
        assert_eq!(f.log.borrow().pauses, [(true, PIECE_TIME); 3]);
        assert_eq!(f.log.borrow().written, 3 * PIECE);
        assert_eq!(unsent.load(Ordering::Relaxed), PIECE);

        Core::finish_output(&f.core).unwrap();
        assert_eq!(f.log.borrow().written, 4 * PIECE);
        assert_eq!(unsent.load(Ordering::Relaxed), 0);
    }

    /// WHY: a read that blocks cannot send anything any more. If the peer waits
    /// for what the limit held back, neither side would go on.
    #[test]
    fn output_held_back_leaves_before_a_read_that_blocks() {
        let (f, _) = paced_receiver(|peer| {
            peer.input = b"answer".to_vec();
            peer.input_at = Duration::ZERO;
            peer.polled = false;
        });

        CoreReader::new(&f.core).read_exact(&mut [0; 6]).unwrap();

        assert_eq!(f.log.borrow().written, 4 * PIECE);
    }

    /// WHY: with a low limit a full queue of requests takes minutes. The report of
    /// a failed receiver stands behind it, and the user waits for that.
    #[test]
    fn a_failed_receivers_report_does_not_wait_for_the_limit() {
        let (f, _) = paced_receiver(|_| {});

        Core::begin_exit(&f.core);
        CoreWriter::new(&f.core).write_all(b"report").unwrap();
        Core::finish_output(&f.core).unwrap();

        assert_eq!(f.log.borrow().written, 4 * PIECE + 6);
        assert!(f.log.borrow().pauses.is_empty());
    }
}
