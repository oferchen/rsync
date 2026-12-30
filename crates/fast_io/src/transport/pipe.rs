//! A [`Transport`] over two handles that can only block, such as the pipes a
//! remote shell gives a server on Windows.
//!
//! Windows cannot say when such a pipe is ready. A handle opened for
//! synchronous use takes no overlapped call, and the room it reports for a write
//! shrinks while the reader waits, so an empty pipe can look full. So a thread
//! reads, a thread writes, and [`Transport::wait`] sleeps until one of them has
//! changed something.

use std::collections::VecDeque;
#[cfg(windows)]
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use super::BlockingStreams;
use super::{Readiness, Transport, attribute_to_shutdown, retry_interrupted};

/// Bytes read ahead at most. Only the peer's data fills it.
const INPUT_LIMIT: usize = 64 * 1024;

/// Bytes asked for in one read.
const READ_SIZE: usize = 32 * 1024;

/// Bytes taken and not yet handed over at most. A write counts as output for
/// `--timeout` once it is taken, so this is small.
const OUTPUT_LIMIT: usize = 32 * 1024;

/// Bytes handed over in one write. A write into a full pipe returns only when
/// the peer has taken as much as it holds. Until then nothing shows that the
/// peer is alive, so a peer slower than this size in one `--timeout` is given up.
const WRITE_SIZE: usize = 4 * 1024;

/// How long the last bytes may take after an error, a timeout or a signal. A
/// peer that takes nothing holds the process up for no longer.
///
/// upstream: cleanup.c _exit_cleanup() `if (am_server && exit_code) msleep(100)`
const LAST_BYTES_WAIT: Duration = Duration::from_millis(100);

/// What the two threads and the transport share.
#[derive(Default)]
struct State {
    /// Read and not yet asked for.
    input: VecDeque<u8>,
    /// How the input has ended. It counts once `input` is empty.
    input_end: Option<io::Result<()>>,
    /// Taken and not yet with the writer thread.
    output: VecDeque<u8>,
    /// Bytes of the write that is going on.
    writing: usize,
    /// Why no more can be written.
    output_error: Option<io::Error>,
    /// What [`Transport::finish_writes`] last found left. While it is set, a wait
    /// for output ends when less is left.
    finishing: Option<usize>,
    /// The transport is gone.
    closed: bool,
}

impl State {
    /// Bytes taken and not yet handed over.
    fn unwritten(&self) -> usize {
        self.output.len() + self.writing
    }

    /// Whether one more read could go over the limit.
    fn input_is_full(&self) -> bool {
        self.input.len() + READ_SIZE > INPUT_LIMIT
    }

    fn is_readable(&self) -> bool {
        !self.input.is_empty() || self.input_end.is_some()
    }

    fn is_writable(&self) -> bool {
        self.output_error.is_some()
            || match self.finishing {
                Some(left) => self.unwritten() < left,
                None => self.unwritten() < OUTPUT_LIMIT,
            }
    }

    /// Fails with the error the writer thread met, each time it is asked.
    fn check_output(&self) -> io::Result<()> {
        match &self.output_error {
            Some(error) => Err(again(error)),
            None => Ok(()),
        }
    }
}

/// `error` once more, as every later call on a broken pipe reports it.
fn again(error: &io::Error) -> io::Error {
    error
        .raw_os_error()
        .map_or_else(|| error.kind().into(), io::Error::from_raw_os_error)
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Input has arrived or ended, or output was handed over or has failed.
    progress: Condvar,
    /// Input was taken, or the transport is gone.
    input_taken: Condvar,
    /// There is output, or the transport is gone.
    output_given: Condvar,
}

impl Shared {
    /// The state. No thread leaves it half changed, so a panic does not spoil it.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads `source` to its end, never more than [`INPUT_LIMIT`] ahead.
    fn read_all(&self, mut source: impl Read) {
        let mut chunk = vec![0; READ_SIZE];
        loop {
            let state = self
                .input_taken
                .wait_while(self.lock(), |state| !state.closed && state.input_is_full())
                .unwrap_or_else(PoisonError::into_inner);
            if state.closed {
                return;
            }
            drop(state);
            let result = retry_interrupted(|| source.read(&mut chunk));
            let mut state = self.lock();
            match result {
                Ok(0) => state.input_end = Some(Ok(())),
                Ok(n) => state.input.extend(&chunk[..n]),
                Err(error) => state.input_end = Some(Err(error)),
            }
            let ended = state.input_end.is_some();
            drop(state);
            self.progress.notify_one();
            if ended {
                return;
            }
        }
    }

    /// Writes to `sink` what the transport has taken, until that is all and the
    /// transport is gone.
    fn write_all(&self, mut sink: impl Write) {
        let mut piece = Vec::with_capacity(WRITE_SIZE);
        loop {
            let mut state = self
                .output_given
                .wait_while(self.lock(), |state| {
                    !state.closed && state.output.is_empty()
                })
                .unwrap_or_else(PoisonError::into_inner);
            let len = state.output.len().min(WRITE_SIZE);
            if len == 0 {
                return;
            }
            piece.clear();
            piece.extend(state.output.drain(..len));
            state.writing = len;
            drop(state);
            let result = sink.write_all(&piece);
            let mut state = self.lock();
            state.writing = 0;
            let failed = result.is_err();
            if let Err(error) = result {
                state.output.clear();
                state.output_error = Some(error);
            }
            drop(state);
            self.progress.notify_one();
            if failed {
                return;
            }
        }
    }
}

/// A [`Transport`] over an input and an output that block, waited on together.
///
/// A write is done here once its bytes are taken, so whoever ends the process
/// asks [`Transport::finish_writes`] first. When the transport is dropped with
/// bytes left, after an error for example, it gives them 100 ms.
///
/// The threads are not joined: one that is blocked in a call ends with the
/// connection or with the process. The input belongs to the transport, as bytes
/// that were read ahead are lost with it.
struct PipeTransport {
    shared: Arc<Shared>,
    /// [`LAST_BYTES_WAIT`], but for a test.
    last_bytes_wait: Duration,
}

impl PipeTransport {
    /// Starts reading `input` and writing `output`.
    ///
    /// # Errors
    ///
    /// Returns the error of starting a thread.
    fn new(
        input: impl Read + Send + 'static,
        output: impl Write + Send + 'static,
    ) -> io::Result<Self> {
        // Dropped if the second thread does not start, which ends the first.
        let transport = Self {
            shared: Arc::default(),
            last_bytes_wait: LAST_BYTES_WAIT,
        };
        let shared = Arc::clone(&transport.shared);
        thread::Builder::new()
            .name("pipe-reader".to_owned())
            .spawn(move || shared.read_all(input))?;
        let shared = Arc::clone(&transport.shared);
        thread::Builder::new()
            .name("pipe-writer".to_owned())
            .spawn(move || shared.write_all(output))?;
        Ok(transport)
    }
}

impl Transport for PipeTransport {
    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let mut state = self.shared.lock();
        if state.input.is_empty() {
            return match &state.input_end {
                None => Ok(None),
                Some(Ok(())) if crate::signal::shutdown_requested() => {
                    Err(crate::signal::shutdown_error())
                }
                Some(Ok(())) => Ok(Some(0)),
                Some(Err(error)) => attribute_to_shutdown(Err(again(error))),
            };
        }
        let n = state.input.read(buf)?;
        drop(state);
        self.shared.input_taken.notify_one();
        Ok(Some(n))
    }

    fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
        let mut state = self.shared.lock();
        attribute_to_shutdown(state.check_output())?;
        state.finishing = None;
        let n = buf.len().min(OUTPUT_LIMIT - state.unwritten());
        if n == 0 && !buf.is_empty() {
            return Ok(None);
        }
        state.output.extend(&buf[..n]);
        drop(state);
        self.shared.output_given.notify_one();
        Ok(Some(n))
    }

    fn wait(
        &mut self,
        input: bool,
        output: bool,
        timeout: Option<Duration>,
    ) -> io::Result<Readiness> {
        let ready = |state: &State| Readiness {
            readable: input && state.is_readable(),
            writable: output && state.is_writable(),
        };
        let idle = |state: &mut State| ready(state) == Readiness::default();
        let state = self.shared.lock();
        let progress = &self.shared.progress;
        let state = match timeout {
            None => progress
                .wait_while(state, idle)
                .unwrap_or_else(PoisonError::into_inner),
            Some(timeout) => {
                progress
                    .wait_timeout_while(state, timeout, idle)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
        if crate::signal::shutdown_requested() {
            return Err(crate::signal::shutdown_error());
        }
        Ok(ready(&state))
    }

    fn finish_writes(&mut self) -> io::Result<usize> {
        let mut state = self.shared.lock();
        attribute_to_shutdown(state.check_output())?;
        let left = state.unwritten();
        state.finishing = (left > 0).then_some(left);
        Ok(left)
    }
}

impl Drop for PipeTransport {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.closed = true;
        self.shared.input_taken.notify_one();
        self.shared.output_given.notify_one();
        drop(self.shared.progress.wait_timeout_while(
            state,
            self.last_bytes_wait,
            |state| state.output_error.is_none() && state.unwritten() > 0,
        ));
    }
}

/// The transport over `input` and `output`, the standard handles of a server.
///
/// Two threads must not use one two-way pipe or socket at the same time. Windows
/// makes the write wait for the read there, or std ends the process. Such an
/// `input` and `output` are read and written in turn, as [`BlockingStreams`].
///
/// # Errors
///
/// Returns the error of starting a thread.
#[cfg(windows)]
pub fn over_files(input: File, output: File) -> io::Result<Box<dyn Transport>> {
    if is_one_object(&input, &output) {
        return Ok(Box::new(BlockingStreams::new(input, output)));
    }
    Ok(Box::new(PipeTransport::new(input, output)?))
}

/// Whether both handles stand for the same open pipe, socket or file.
#[cfg(windows)]
fn is_one_object(a: &File, b: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CompareObjectHandles;

    // SAFETY: both handles are open, as their files are borrowed for the call,
    // and it only compares them. std has no call that does so.
    unsafe { CompareObjectHandles(a.as_raw_handle(), b.as_raw_handle()) != 0 }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};

    use super::*;

    const NOW: Option<Duration> = Some(Duration::ZERO);

    /// An input that gives what the test sends, and ends when the test hangs up.
    struct Sent(Receiver<&'static [u8]>);

    impl Read for Sent {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let bytes = self.0.recv().unwrap_or_default();
            buf[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    /// An output that takes one write for each permit of the test, and breaks
    /// when the test hangs up.
    struct Held {
        permits: Receiver<()>,
        written: Sender<Vec<u8>>,
    }

    impl Write for Held {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.permits
                .recv()
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
            let _ = self.written.send(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Peer {
        /// Input for the transport.
        input: Sender<&'static [u8]>,
        /// Lets the peer take writes.
        permits: Sender<()>,
        /// What the peer has taken.
        written: Receiver<Vec<u8>>,
    }

    fn pair() -> (PipeTransport, Peer) {
        let (input, sent) = mpsc::channel();
        let (permits, held) = mpsc::channel();
        let (written_tx, written) = mpsc::channel();
        let output = Held {
            permits: held,
            written: written_tx,
        };
        let transport = PipeTransport::new(Sent(sent), output).expect("threads");
        let peer = Peer {
            input,
            permits,
            written,
        };
        (transport, peer)
    }

    /// Writes until there is no room, and returns how much was taken.
    fn fill(transport: &mut PipeTransport) -> usize {
        let mut taken = 0;
        while let Some(n) = transport.try_write(&[7; 10_000]).unwrap() {
            taken += n;
        }
        taken
    }

    /// WHY: with a peer that takes nothing, a blocking write never came back, so
    /// nobody looked at `--timeout` and nobody read what the peer sent.
    #[test]
    fn a_blocked_output_neither_blocks_a_wait_nor_hides_the_input() {
        let (mut t, peer) = pair();
        assert_eq!(fill(&mut t), OUTPUT_LIMIT);
        assert_eq!(t.wait(true, true, NOW).unwrap(), Readiness::default());

        peer.input.send(b"peer").unwrap();

        let ready = t.wait(true, true, None).unwrap();
        assert!(ready.readable && !ready.writable);
        let mut buf = [0; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(4));
        assert_eq!(&buf[..4], b"peer");
        assert_eq!(t.try_read(&mut buf).unwrap(), None);
    }

    /// WHY: a peer that sends its last bytes and hangs up has still sent them.
    #[test]
    fn the_end_of_the_input_comes_after_all_of_it() {
        let data: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let mut t = PipeTransport::new(Cursor::new(data.clone()), io::sink()).unwrap();
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0; 10_000];
        loop {
            assert!(t.wait(true, false, None).unwrap().readable);
            match t.try_read(&mut buf).unwrap() {
                Some(0) => break,
                Some(n) => got.extend(&buf[..n]),
                None => {}
            }
        }
        assert!(got == data, "{} of {} bytes", got.len(), data.len());
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(0), "it stays the end");
    }

    /// WHY: a connection that breaks is not one that was closed, and what came
    /// before it broke may say why.
    #[test]
    fn a_failed_read_is_reported_after_the_data_and_again() {
        struct Breaks(Option<&'static [u8]>);
        impl Read for Breaks {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let Some(bytes) = self.0.take() else {
                    return Err(io::ErrorKind::ConnectionReset.into());
                };
                buf[..bytes.len()].copy_from_slice(bytes);
                Ok(bytes.len())
            }
        }
        let mut t = PipeTransport::new(Breaks(Some(b"why")), io::sink()).unwrap();
        let mut buf = [0; 8];
        t.wait(true, false, None).unwrap();
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(3));
        for _ in 0..2 {
            assert!(t.wait(true, false, None).unwrap().readable);
            let error = t.try_read(&mut buf).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        }
    }

    /// WHY: with one two-way object for both directions a write would wait for
    /// the read of the other thread, and the peer for that write.
    #[cfg(windows)]
    #[test]
    fn one_object_for_both_directions_gets_no_threads() {
        let one = tempfile::tempfile().unwrap();
        let other = tempfile::tempfile().unwrap();
        let same = over_files(one.try_clone().unwrap(), one).unwrap();
        assert!(!same.can_poll());
        let two = over_files(tempfile::tempfile().unwrap(), other).unwrap();
        assert!(two.can_poll());
    }

    /// WHY: the bytes that wait here are memory. A peer that sends faster than
    /// the files are written must wait, as it does in front of a full pipe.
    #[test]
    fn no_more_than_the_limit_is_read_ahead() {
        #[derive(Default)]
        struct Counts {
            read: AtomicUsize,
            taken: AtomicUsize,
            too_far: AtomicBool,
        }
        struct Endless(Arc<Counts>);
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let read = self.0.read.fetch_add(buf.len(), Ordering::SeqCst) + buf.len();
                if read > self.0.taken.load(Ordering::SeqCst) + INPUT_LIMIT {
                    self.0.too_far.store(true, Ordering::SeqCst);
                }
                Ok(buf.len())
            }
        }
        let counts = Arc::new(Counts::default());
        let mut t = PipeTransport::new(Endless(Arc::clone(&counts)), io::sink()).unwrap();
        let mut buf = [0; 1000];
        for _ in 0..1000 {
            t.wait(true, false, None).unwrap();
            // Counted first: the thread may read on as soon as they are taken.
            counts.taken.fetch_add(buf.len(), Ordering::SeqCst);
            let n = t.try_read(&mut buf).unwrap().expect("input");
            counts.taken.fetch_sub(buf.len() - n, Ordering::SeqCst);
        }
        assert!(!counts.too_far.load(Ordering::SeqCst));
    }

    /// WHY: room is how a slow peer shows that it is alive. If it showed only
    /// once everything was taken, `--timeout` would give such a peer up.
    #[test]
    fn each_small_piece_that_leaves_makes_room() {
        let (mut t, peer) = pair();
        fill(&mut t);

        peer.permits.send(()).unwrap();

        assert!(t.wait(false, true, None).unwrap().writable);
        assert_eq!(t.try_write(&[7; OUTPUT_LIMIT]).unwrap(), Some(WRITE_SIZE));
        assert_eq!(peer.written.recv().unwrap(), [7; WRITE_SIZE]);
    }

    /// WHY: the write that fails runs after its bytes were taken. If the error
    /// were lost, a sender whose peer has gone would report success.
    #[test]
    fn a_failed_write_is_reported_by_every_later_call() {
        let (mut t, peer) = pair();
        fill(&mut t);

        drop(peer.permits);

        assert!(t.wait(false, true, None).unwrap().writable);
        for _ in 0..2 {
            let error = t.try_write(b"x").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            let error = t.finish_writes().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        }
    }

    /// WHY: a process that ends while bytes are still here cuts the peer off.
    /// The wait for them must end with each piece, or a slow peer would look
    /// like a silent one at the very end.
    #[test]
    fn finishing_waits_for_each_piece_until_nothing_is_left() {
        let (mut t, peer) = pair();
        assert_eq!(t.finish_writes().unwrap(), 0);
        t.try_write(&[7; 2 * WRITE_SIZE + 1]).unwrap();
        for left in [2 * WRITE_SIZE + 1, WRITE_SIZE + 1, 1] {
            assert_eq!(t.finish_writes().unwrap(), left);
            assert!(!t.wait(false, true, NOW).unwrap().writable, "{left} left");
            peer.permits.send(()).unwrap();
            assert!(t.wait(false, true, None).unwrap().writable, "{left} left");
        }
        assert_eq!(t.finish_writes().unwrap(), 0);
        let written: usize = peer.written.try_iter().map(|w| w.len()).sum();
        assert_eq!(written, 2 * WRITE_SIZE + 1);
    }

    /// WHY: a server that fails while it finishes still writes its report, and
    /// that needs room, not an empty buffer.
    #[test]
    fn a_write_ends_the_finishing() {
        let (mut t, _peer) = pair();
        t.try_write(b"last").unwrap();
        assert_eq!(t.finish_writes().unwrap(), 4);
        assert!(!t.wait(false, true, NOW).unwrap().writable);

        assert_eq!(t.try_write(b"report").unwrap(), Some(6));

        assert!(t.wait(false, true, NOW).unwrap().writable);
        assert_eq!(t.finish_writes().unwrap(), 10);
    }

    /// WHY: an error before the transfer, a timeout and a signal end the server
    /// without finishing. On Unix the pipe holds the last bytes by then.
    #[test]
    fn dropping_the_transport_hands_the_last_bytes_over() {
        let (mut t, peer) = pair();
        // The limit is for a stuck peer. This one takes everything.
        t.last_bytes_wait = Duration::from_secs(3600);
        t.try_write(&[7; WRITE_SIZE + 1]).unwrap();
        let dropping = thread::spawn(move || drop(t));
        for _ in 0..2 {
            peer.permits.send(()).unwrap();
        }
        dropping.join().unwrap();
        let written: usize = peer.written.try_iter().map(|w| w.len()).sum();
        assert_eq!(written, WRITE_SIZE + 1);
    }

    /// WHY: neither a peer that takes nothing nor one that sends nothing may keep
    /// the process alive. Without a limit this test would not end.
    #[test]
    fn dropping_the_transport_does_not_wait_for_a_stuck_peer() {
        let (mut t, _peer) = pair();
        fill(&mut t);
        drop(t);
    }
}
