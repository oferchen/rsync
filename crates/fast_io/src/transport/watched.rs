//! A [`Transport`] over two handles that can only block, such as the pipes a
//! remote shell gives a server on Windows, that still keeps `--timeout`.
//!
//! Windows cannot say when such a pipe is ready. A handle opened for synchronous
//! use takes no overlapped call, and the room it reports for a write shrinks
//! while the reader waits, so an empty pipe can look full. So every call is made
//! directly, and a thread watches the clock and cancels a call that takes too
//! long. A call costs no switch of threads that way.

#[cfg(windows)]
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::{BlockingStreams, Readiness, Transport};
use crate::late_wait::LateWaits;

/// How long one call may block.
#[derive(Clone, Copy, Debug)]
pub struct CallLimits {
    /// A read. It can go on afterwards, so the caller looks at its own clock and
    /// sends a keepalive between two of them.
    pub read: Duration,
    /// A write. Nobody knows how much of a cancelled one was taken, so it ends
    /// the connection.
    pub write: Duration,
}

/// Bytes handed over in one write to a client that is not known to be fast. One
/// that takes fewer in the time a write may last is given up.
const SMALL_WRITE: usize = 4 * 1024;

/// Bytes that must leave without a slow write before whole buffers are written.
/// More than the pipes and sockets on the way hold, as those always look fast.
const PROVEN_FAST: usize = 2 * 1024 * 1024;

/// How often a call that did not end is cancelled again. The thread may not have
/// reached the system call the first time.
const CANCEL_AGAIN: Duration = Duration::from_millis(10);

/// A call that is going on.
struct Call {
    limit: Duration,
    end: Instant,
    cancelled: bool,
}

/// What the calls and the watching thread share.
struct State {
    call: Option<Call>,
    /// The shorter limit. The thread sleeps that long when there is no call, as
    /// one that begins meanwhile does not end earlier.
    shortest: Duration,
    closed: bool,
}

impl State {
    /// How long to sleep before the next look, or `None` if the call has to be
    /// cancelled now. After a `late` look the time says nothing about the peer,
    /// as this process was stopped, so the call gets it once more.
    fn next_look(&mut self, now: Instant, late: bool) -> Option<Duration> {
        let Some(call) = &mut self.call else {
            return Some(self.shortest);
        };
        if late && !call.cancelled {
            call.end = now + call.limit;
        }
        let left = call.end.saturating_duration_since(now);
        call.cancelled |= left.is_zero();
        (!call.cancelled).then_some(left)
    }
}

struct Watch {
    state: Mutex<State>,
    closed: Condvar,
}

impl Watch {
    /// The state. No thread leaves it half changed, so a panic does not spoil it.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes `call`. `None` means that it was cancelled after `limit`. A call that
    /// succeeded although it was cancelled keeps its result.
    ///
    /// `call` must do nothing but the read or write that is to be cancelled.
    fn within<T>(
        &self,
        limit: Duration,
        call: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        self.lock().call = Some(Call {
            limit,
            end: Instant::now() + limit,
            cancelled: false,
        });
        let result = call();
        let cancelled = self.lock().call.take().is_some_and(|call| call.cancelled);
        match result {
            Err(error) if cancelled && error.kind() == io::ErrorKind::TimedOut => Ok(None),
            other => other.map(Some),
        }
    }

    /// Cancels each call that passes its limit, until the transport is gone.
    ///
    /// `cancel` runs under the lock, which a call needs when it ends. So it never
    /// meets what the thread does next, such as a write to a file.
    fn run(&self, cancel: impl Fn()) {
        let mut waits = LateWaits::default();
        let mut late = false;
        let mut state = self.lock();
        while !state.closed {
            let sleep = match state.next_look(Instant::now(), late) {
                Some(left) => left,
                None => {
                    cancel();
                    CANCEL_AGAIN
                }
            };
            let began = Instant::now();
            state = self
                .closed
                .wait_timeout(state, sleep)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            late = waits.forgive(sleep, began.elapsed());
        }
    }
}

/// How much one write carries.
///
/// A write returns when the peer has taken all of it, and until then nothing
/// shows that the peer is alive. Small writes show that sooner for a slow peer,
/// large ones cost less with a fast one.
#[derive(Default)]
struct Pace {
    /// Bytes written since the last slow write, up to [`PROVEN_FAST`].
    fast: usize,
}

impl Pace {
    /// How many of `offered` bytes the next write carries.
    fn share(&self, offered: usize) -> usize {
        if self.fast < PROVEN_FAST {
            offered.min(SMALL_WRITE)
        } else {
            offered
        }
    }

    /// Records a write of `n` bytes that `took` this long and may last `limit`.
    fn record(&mut self, n: usize, took: Duration, limit: Duration) {
        self.fast = if took < limit / 8 {
            (self.fast + n).min(PROVEN_FAST)
        } else {
            0
        };
    }
}

/// [`BlockingStreams`] whose calls end after a time.
struct WatchedStreams<R, W> {
    streams: BlockingStreams<R, W>,
    limits: CallLimits,
    watch: Arc<Watch>,
    pace: Pace,
    /// The last read brought nothing in its time. The next wait reports it.
    silent: bool,
}

impl<R: Read, W: Write> WatchedStreams<R, W> {
    /// Starts the thread that ends a call with `cancel`: the call then fails with
    /// [`io::ErrorKind::TimedOut`].
    fn new(
        input: R,
        output: W,
        limits: CallLimits,
        cancel: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let watch = Arc::new(Watch {
            state: Mutex::new(State {
                call: None,
                shortest: limits.read.min(limits.write),
                closed: false,
            }),
            closed: Condvar::new(),
        });
        let watching = Arc::clone(&watch);
        thread::Builder::new()
            .name("io-timeout".to_owned())
            .spawn(move || watching.run(cancel))?;
        Ok(Self {
            streams: BlockingStreams::new(input, output),
            limits,
            watch,
            pace: Pace::default(),
            silent: false,
        })
    }
}

impl<R: Read, W: Write> Transport for WatchedStreams<R, W> {
    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let streams = &mut self.streams;
        let read = self
            .watch
            .within(self.limits.read, || streams.try_read(buf))?;
        self.silent = read.is_none();
        Ok(read.flatten())
    }

    fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
        let limit = self.limits.write;
        let buf = &buf[..self.pace.share(buf.len())];
        let streams = &mut self.streams;
        let began = Instant::now();
        let written = self
            .watch
            .within(limit, || streams.try_write(buf))?
            .ok_or(io::ErrorKind::TimedOut)?;
        self.pace.record(buf.len(), began.elapsed(), limit);
        Ok(written)
    }

    /// As with [`BlockingStreams`] the calls wait, not this. After a read that
    /// brought nothing in its time it says once that nothing is ready.
    fn wait(
        &mut self,
        input: bool,
        output: bool,
        timeout: Option<Duration>,
    ) -> io::Result<Readiness> {
        if !output && std::mem::take(&mut self.silent) {
            return Ok(Readiness::default());
        }
        self.streams.wait(input, output, timeout)
    }

    fn can_poll(&self) -> bool {
        self.streams.can_poll()
    }

    fn pause(&mut self, input: bool, period: Duration) -> io::Result<Readiness> {
        self.streams.pause(input, period)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.streams.flush()
    }
}

impl<R, W> Drop for WatchedStreams<R, W> {
    fn drop(&mut self) {
        self.watch.lock().closed = true;
        self.watch.closed.notify_one();
    }
}

/// The transport over `input` and `output`, the standard handles of a server.
/// Without `limits` its calls wait for ever.
///
/// It must stay on the thread that makes it, as only the calls of that thread are
/// cancelled.
///
/// # Errors
///
/// Returns the error of duplicating a handle or of starting the thread.
#[cfg(windows)]
pub fn over_files(
    input: File,
    output: File,
    limits: Option<CallLimits>,
) -> io::Result<Box<dyn Transport>> {
    let Some(limits) = limits else {
        return Ok(Box::new(BlockingStreams::new(input, output)));
    };
    let cancel = cancel_calls_of_this_thread([input.try_clone()?, output.try_clone()?])?;
    let streams = WatchedStreams::new(input, output, limits, cancel)?;
    Ok(Box::new(streams))
}

/// Makes a function that ends, from another thread, the call that the current
/// thread makes on one of `files`. That call fails with
/// `ERROR_OPERATION_ABORTED`, which is [`io::ErrorKind::TimedOut`].
#[cfg(windows)]
fn cancel_calls_of_this_thread(files: [File; 2]) -> io::Result<impl Fn() + Send + 'static> {
    use std::os::windows::io::{AsRawHandle, BorrowedHandle};
    use windows_sys::Win32::System::IO::{CancelIoEx, CancelSynchronousIo};
    use windows_sys::Win32::System::Threading::GetCurrentThread;

    // SAFETY: the pseudo handle of the current thread is always valid. The clone
    // is a real handle that names this thread for the others too.
    let this_thread = unsafe { BorrowedHandle::borrow_raw(GetCurrentThread()) };
    let thread = this_thread.try_clone_to_owned()?;
    Ok(move || {
        // SAFETY: this closure owns the handle. std has no call that cancels a
        // blocked read or write.
        if unsafe { CancelSynchronousIo(thread.as_raw_handle()) } != 0 {
            return;
        }
        // The thread waits for a handle that was opened for overlapped calls, or
        // has not reached the call yet.
        for file in &files {
            // SAFETY: as above. Without an OVERLAPPED it cancels every call of
            // this process on the file, and only that thread makes any.
            unsafe { CancelIoEx(file.as_raw_handle(), std::ptr::null()) };
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};

    use super::*;

    /// Limits that pass at once. The peers here never answer in time, so it does
    /// not matter how long the machine really takes.
    const SHORT: CallLimits = CallLimits {
        read: Duration::from_millis(1),
        write: Duration::from_millis(1),
    };

    const SECOND: Duration = Duration::from_secs(1);

    /// What a blocked call gets: the peer's bytes, or the end by `cancel`.
    type Answer = io::Result<&'static [u8]>;

    /// A handle whose calls block until `cancel` answers.
    struct Held(Receiver<Answer>);

    impl Held {
        fn new() -> (Self, Sender<Answer>) {
            let (answers, held) = mpsc::channel();
            (Self(held), answers)
        }

        fn wait(&self) -> Answer {
            self.0.recv().expect("cancel answers every call")
        }
    }

    impl Read for Held {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let bytes = self.wait()?;
            buf[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    impl Write for Held {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Ok(self.wait()?.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn aborted() -> Answer {
        Err(io::ErrorKind::TimedOut.into())
    }

    /// A transport whose input is held until its call is cancelled, which gives it
    /// what `answer` makes.
    fn held_input(answer: impl Fn() -> Answer + Send + 'static) -> WatchedStreams<Held, io::Sink> {
        let (input, answers) = Held::new();
        let cancel = move || {
            // It can be called once more before the call has returned.
            let _ = answers.send(answer());
        };
        WatchedStreams::new(input, io::sink(), SHORT, cancel).unwrap()
    }

    /// WHY: a server whose client never sends anything waited in this read for
    /// ever. It must come back, and the caller must learn from the wait that
    /// nothing came, as that is where it looks at `--timeout`.
    #[test]
    fn a_silent_read_ends_and_the_next_wait_says_so_once() {
        let mut t = held_input(aborted);
        assert_eq!(t.try_read(&mut [0; 8]).unwrap(), None);
        assert!(!t.wait(true, false, None).unwrap().readable);
        assert!(t.wait(true, false, None).unwrap().readable, "it goes on");
    }

    /// WHY: nobody knows how much of a cancelled write was taken, so a second try
    /// would send bytes twice. The run has to end, and as a timeout.
    #[test]
    fn a_write_that_the_peer_does_not_take_ends_as_a_timeout() {
        let (output, answers) = Held::new();
        let cancel = move || {
            let _ = answers.send(aborted());
        };
        let mut t = WatchedStreams::new(io::empty(), output, SHORT, cancel).unwrap();
        let error = t.try_write(b"data").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// WHY: a cancel that comes before the call has reached the system finds
    /// nothing, and the call would block for ever.
    #[test]
    fn a_call_is_cancelled_until_it_ends() {
        let (input, answers) = Held::new();
        let cancels = AtomicUsize::new(0);
        let cancel = move || {
            if cancels.fetch_add(1, Ordering::Relaxed) == 2 {
                let _ = answers.send(aborted());
            }
        };
        let mut t = WatchedStreams::new(input, io::sink(), SHORT, cancel).unwrap();
        assert_eq!(t.try_read(&mut [0; 8]).unwrap(), None);
    }

    /// WHY: the bytes can arrive in the same moment. They are gone from the pipe
    /// then, so a call that says that nothing came would lose them.
    #[test]
    fn a_call_that_succeeds_although_it_was_cancelled_keeps_its_result() {
        let mut t = held_input(|| Ok(b"late"));
        let mut buf = [0; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(4));
        assert_eq!(&buf[..4], b"late");
        assert!(t.wait(true, false, None).unwrap().readable);
    }

    /// WHY: an error of the connection says more than the time that has passed.
    #[test]
    fn a_broken_connection_is_not_a_timeout() {
        let mut t = held_input(|| Err(io::ErrorKind::ConnectionReset.into()));
        let error = t.try_read(&mut [0; 8]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    }

    /// WHY: a cancel names the thread and not the call. If the call could return
    /// while one is on its way, that would end what the thread does next, such as
    /// a write to a file of the user.
    #[test]
    fn no_call_returns_while_it_is_being_cancelled() {
        let (input, answers) = Held::new();
        let finished = Arc::new(AtomicBool::new(false));
        let finishing = Arc::clone(&finished);
        let cancel = move || {
            finishing.store(false, Ordering::SeqCst);
            let _ = answers.send(aborted());
            // Time for the other thread to return, if nothing holds it.
            thread::sleep(Duration::from_millis(20));
            finishing.store(true, Ordering::SeqCst);
        };
        let mut t = WatchedStreams::new(input, io::sink(), SHORT, cancel).unwrap();
        assert_eq!(t.try_read(&mut [0; 8]).unwrap(), None);
        assert!(finished.load(Ordering::SeqCst));
    }

    /// A state with a call of five seconds that began at `start`, or with none.
    fn state(start: Option<Instant>) -> State {
        State {
            call: start.map(|start| Call {
                limit: 5 * SECOND,
                end: start + 5 * SECOND,
                cancelled: false,
            }),
            shortest: 3 * SECOND,
            closed: false,
        }
    }

    /// WHY: the thread is not woken for each call. It must not sleep past the end
    /// of one that begins while it sleeps.
    #[test]
    fn the_thread_sleeps_no_longer_than_a_call_may_last() {
        let start = Instant::now();
        assert_eq!(state(None).next_look(start, false), Some(3 * SECOND));
        let mut state = state(Some(start));
        assert_eq!(state.next_look(start + SECOND, false), Some(4 * SECOND));
        assert_eq!(state.next_look(start + 5 * SECOND, false), None);
        assert_eq!(state.next_look(start + 6 * SECOND, true), None, "for good");
    }

    /// WHY: after a pause of the whole machine every limit has passed, and the
    /// peer had no chance to answer.
    #[test]
    fn a_call_gets_its_time_again_after_a_late_look() {
        let start = Instant::now();
        let mut state = state(Some(start));
        let woken = start + 900 * SECOND;
        assert_eq!(state.next_look(woken, true), Some(5 * SECOND));
        assert_eq!(state.next_look(woken + 5 * SECOND, false), None);
    }

    /// WHY: a slow client that still takes data must not be given up, and small
    /// writes would make a large copy to a fast one much slower. What the pipes on
    /// the way hold leaves at once and proves nothing.
    #[test]
    fn whole_buffers_go_only_to_a_client_that_has_been_fast() {
        const WHOLE: usize = 64 * 1024;
        let limit = 8 * SECOND;
        let mut pace = Pace::default();
        for _ in 0..PROVEN_FAST / SMALL_WRITE {
            assert_eq!(pace.share(WHOLE), SMALL_WRITE);
            pace.record(SMALL_WRITE, SECOND / 2, limit);
        }
        assert_eq!(pace.share(WHOLE), WHOLE);
        pace.record(WHOLE, SECOND, limit);
        assert_eq!(pace.share(WHOLE), SMALL_WRITE, "it has become slow");
    }

    /// WHY: the tests above bring their own `cancel`. This one blocks in the
    /// system, on the kind of pipe that a Rust program gives its child.
    #[cfg(windows)]
    #[test]
    fn a_blocked_call_on_a_real_pipe_ends() {
        use std::os::windows::io::OwnedHandle;

        let (input, _client_writes) = io::pipe().unwrap();
        let (_client_reads, output) = io::pipe().unwrap();
        let input = File::from(OwnedHandle::from(input));
        let output = File::from(OwnedHandle::from(output));
        let mut t = over_files(input, output, Some(SHORT)).unwrap();
        assert_eq!(t.try_read(&mut [0; 8]).unwrap(), None);
        // Nobody reads, so the pipe is full at some time.
        let error = loop {
            if let Err(error) = t.try_write(&[7; SMALL_WRITE]) {
                break error;
            }
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
