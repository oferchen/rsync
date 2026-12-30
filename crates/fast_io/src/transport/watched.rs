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

/// How long to wait before a call that did not end is cancelled again. The thread
/// may not have reached the system call the first time.
const CANCEL_AGAIN: Duration = Duration::from_millis(10);

/// How often a call is at least cancelled before the process ends without it, for
/// five seconds or a little longer.
///
/// A driver need not obey. Less time could end a run whose thread has only not had
/// its turn yet.
const CANCELS: u32 = 500;

/// A call that is going on.
struct Call {
    /// On the clock of [`awake`].
    began: Duration,
    limit: Duration,
    cancels: u32,
}

/// What the calls and the watching thread share.
struct State {
    call: Option<Call>,
    /// The shorter limit. The thread never sleeps longer, as the next call can
    /// begin at once and end after that time.
    shortest: Duration,
    /// The longer limit, the whole `--timeout`. A read that cannot be cancelled may
    /// still get its bytes until then.
    longest: Duration,
    /// [`CANCELS`], but for a test.
    cancels: u32,
    closed: bool,
}

/// What the watching thread does next.
#[derive(Debug, PartialEq)]
enum Look {
    Sleep(Duration),
    Cancel,
    GiveUp,
}

impl State {
    fn look(&mut self, now: Duration) -> Look {
        let Some(call) = &mut self.call else {
            return Look::Sleep(self.shortest);
        };
        let left = (call.began + call.limit).saturating_sub(now);
        if !left.is_zero() {
            return Look::Sleep(left.min(self.shortest));
        }
        if call.cancels >= self.cancels && now >= call.began + self.longest {
            return Look::GiveUp;
        }
        call.cancels += 1;
        Look::Cancel
    }
}

/// For how long the machine has been awake. While it sleeps no peer can answer,
/// so that time counts for no limit.
///
/// The caller's own clock goes on in that time. So a client that is silent when the
/// machine wakes up gets what is left of the limit of the read, and then the caller
/// finds that the whole timeout has passed.
#[cfg(windows)]
fn awake() -> Duration {
    use windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;

    let mut ticks = 0;
    // SAFETY: it only writes the number, in units of 100 ns. std has no clock that
    // stops while the machine sleeps.
    unsafe { QueryUnbiasedInterruptTime(&raw mut ticks) };
    Duration::from_nanos(ticks * 100)
}

/// Any clock will do for the tests.
#[cfg(not(windows))]
fn awake() -> Duration {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    START.elapsed()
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
    /// succeeded although it was cancelled keeps its result: the system ends each
    /// one either with its bytes or with the error, never with both.
    ///
    /// `call` must do nothing but the read or write that is to be cancelled.
    fn within<T>(
        &self,
        limit: Duration,
        call: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        self.lock().call = Some(Call {
            began: awake(),
            limit,
            cancels: 0,
        });
        let result = call();
        let cancelled = self.lock().call.take().is_some_and(|call| call.cancels > 0);
        match result {
            Err(error) if cancelled && error.kind() == io::ErrorKind::TimedOut => Ok(None),
            other => other.map(Some),
        }
    }

    /// Cancels each call that passes its limit, until the transport is gone. If one
    /// does not end, `give_up` ends the process.
    ///
    /// `cancel` runs under the lock, which a call needs when it ends. So it never
    /// meets what the thread does next, such as a write to a file.
    fn run(&self, cancel: impl Fn(), give_up: impl FnOnce()) {
        let mut give_up = Some(give_up);
        let mut state = self.lock();
        while !state.closed {
            let sleep = match state.look(awake()) {
                Look::Sleep(left) => left,
                Look::Cancel => {
                    cancel();
                    CANCEL_AGAIN
                }
                Look::GiveUp => {
                    if let Some(give_up) = give_up.take() {
                        give_up();
                    }
                    CANCEL_AGAIN
                }
            };
            state = self
                .closed
                .wait_timeout(state, sleep)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// How much one write carries: [`SMALL_WRITE`] or all that is there.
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
        self.fast = if took <= limit / 4 {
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
    /// A write was cancelled. Nothing can follow it, as nobody knows where in the
    /// stream the peer is.
    broken: bool,
}

impl<R: Read, W: Write> WatchedStreams<R, W> {
    /// Starts the thread that ends a call with `cancel`: the call then fails with
    /// [`io::ErrorKind::TimedOut`]. For `give_up` see [`Watch::run`].
    fn new(
        input: R,
        output: W,
        limits: CallLimits,
        cancel: impl Fn() + Send + 'static,
        give_up: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        let watch = Arc::new(Watch {
            state: Mutex::new(State {
                call: None,
                shortest: limits.read.min(limits.write),
                longest: limits.read.max(limits.write),
                cancels: CANCELS,
                closed: false,
            }),
            closed: Condvar::new(),
        });
        let watching = Arc::clone(&watch);
        thread::Builder::new()
            .name("io-timeout".to_owned())
            .spawn(move || watching.run(cancel, give_up))?;
        Ok(Self {
            streams: BlockingStreams::new(input, output),
            limits,
            watch,
            pace: Pace::default(),
            silent: false,
            broken: false,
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
        if self.broken {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let limit = self.limits.write;
        let buf = &buf[..self.pace.share(buf.len())];
        let streams = &mut self.streams;
        let began = Instant::now();
        let written = self.watch.within(limit, || streams.try_write(buf))?;
        self.broken = written.is_none();
        let written = written.ok_or(io::ErrorKind::TimedOut)?;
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
///
/// Without `limits` its calls wait for ever, and there is no thread. With them a
/// call that lasts too long is cancelled. If the system does not obey, `give_up`
/// is called on another thread. It must end the process.
///
/// The transport must stay on the thread that makes it, as only the calls of that
/// thread are cancelled.
///
/// # Errors
///
/// Returns the error of duplicating a handle or of starting the thread.
#[cfg(windows)]
pub fn over_files(
    input: File,
    output: File,
    limits: Option<CallLimits>,
    give_up: impl FnOnce() + Send + 'static,
) -> io::Result<Box<dyn Transport>> {
    let files = [input.try_clone()?, output.try_clone()?];
    let cancel = || cancel_calls_of_this_thread(files);
    over_streams(input, output, limits, cancel, give_up)
}

/// [`over_files`] for any streams. `cancel` is only made if it is needed.
fn over_streams<C: Fn() + Send + 'static>(
    input: impl Read + 'static,
    output: impl Write + 'static,
    limits: Option<CallLimits>,
    cancel: impl FnOnce() -> io::Result<C>,
    give_up: impl FnOnce() + Send + 'static,
) -> io::Result<Box<dyn Transport>> {
    let Some(limits) = limits else {
        return Ok(Box::new(BlockingStreams::new(input, output)));
    };
    let streams = WatchedStreams::new(input, output, limits, cancel()?, give_up)?;
    Ok(Box::new(streams))
}

/// Makes a function that ends, from another thread, the call that the current
/// thread makes on one of `files`. That call fails with
/// `ERROR_OPERATION_ABORTED`, which is [`io::ErrorKind::TimedOut`].
#[cfg(windows)]
fn cancel_calls_of_this_thread(files: [File; 2]) -> io::Result<impl Fn() + Send + 'static> {
    use std::os::windows::io::{AsRawHandle, BorrowedHandle};
    use windows_sys::Win32::System::IO::CancelSynchronousIo;
    use windows_sys::Win32::System::Threading::GetCurrentThread;

    // SAFETY: the pseudo handle of the current thread is always valid. The clone
    // is a real handle that names this thread for the others too.
    let this_thread = unsafe { BorrowedHandle::borrow_raw(GetCurrentThread()) };
    let thread = this_thread.try_clone_to_owned()?;
    Ok(move || {
        // SAFETY: this closure owns the handle. std has no call that cancels a
        // blocked read or write.
        if unsafe { CancelSynchronousIo(thread.as_raw_handle()) } == 0 {
            // The thread waits for a handle that was opened for overlapped calls,
            // or has not reached the call yet.
            files.iter().for_each(cancel_calls_on);
        }
    })
}

/// Cancels every call that this process makes on `file`.
#[cfg(windows)]
fn cancel_calls_on(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::CancelIoEx;

    // SAFETY: the handle is open for as long as `file` is borrowed. It may be a
    // clone, as both stand for one file object and the calls belong to that. The
    // null pointer means all of them. The transport makes the only calls on
    // standard input and output, one at a time; errors go to standard error, which
    // is another handle.
    unsafe { CancelIoEx(file.as_raw_handle(), std::ptr::null()) };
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

    fn never() {
        panic!("a call that ends needs no more than a cancel");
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
        WatchedStreams::new(input, io::sink(), SHORT, cancel, never).unwrap()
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
        let taking = answers.clone();
        let cancel = move || {
            let _ = answers.send(aborted());
        };
        let mut t = WatchedStreams::new(io::empty(), output, SHORT, cancel, never).unwrap();
        let error = t.try_write(b"data").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        // The peer would take this one now, behind half of the last.
        taking.send(Ok(b"more")).unwrap();
        let error = t.try_write(b"more").unwrap_err();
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
        let mut t = WatchedStreams::new(input, io::sink(), SHORT, cancel, never).unwrap();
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
        let mut t = WatchedStreams::new(input, io::sink(), SHORT, cancel, never).unwrap();
        assert_eq!(t.try_read(&mut [0; 8]).unwrap(), None);
        assert!(finished.load(Ordering::SeqCst));
        assert!(t.watch.lock().call.is_none(), "nothing is left to cancel");
    }

    /// WHY: a driver need not obey a cancel. Without an end `--timeout` would hang
    /// again, now in another place.
    #[test]
    fn a_call_that_cannot_be_cancelled_ends_the_process() {
        let (input, answers) = Held::new();
        // The test cannot end here, so the last resort frees the call instead.
        let give_up = move || answers.send(Ok(b"given up")).unwrap();
        let mut t = WatchedStreams::new(input, io::sink(), SHORT, || {}, give_up).unwrap();
        t.watch.lock().cancels = 3;
        let mut buf = [0; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(8));
        assert_eq!(&buf, b"given up");
    }

    /// Counts the calls that reach it, by how many bytes each one asks for.
    struct Counted(Arc<Mutex<Vec<usize>>>);

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.lock().unwrap().push(buf.len());
            Ok(buf.len())
        }
    }

    impl Write for Counted {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().push(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// WHY: a call for every 4 KiB made a large pull take up to 4.7 times as long.
    /// Nobody who sets no `--timeout` may pay for it, and with one only the first
    /// bytes may.
    #[test]
    fn a_buffer_costs_one_call() {
        const WHOLE: usize = 64 * 1024;
        let long = CallLimits {
            read: Duration::from_secs(3600),
            write: Duration::from_secs(3600),
        };
        for (limits, small) in [(None, 0), (Some(long), PROVEN_FAST / SMALL_WRITE)] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let stream = || Counted(Arc::clone(&calls));
            let cancel = || {
                assert!(limits.is_some(), "no thread without a limit");
                Ok(never)
            };
            let mut t = over_streams(stream(), stream(), limits, cancel, never).unwrap();
            for _ in 0..small {
                assert_eq!(t.try_write(&[7; WHOLE]).unwrap(), Some(SMALL_WRITE));
            }
            calls.lock().unwrap().clear();
            assert_eq!(t.try_write(&[7; WHOLE]).unwrap(), Some(WHOLE));
            assert_eq!(t.try_read(&mut [0; WHOLE]).unwrap(), Some(WHOLE));
            assert_eq!(*calls.lock().unwrap(), [WHOLE, WHOLE]);
        }
    }

    /// WHY: the thread is not woken for each call. It must not sleep past the end
    /// of one that begins while it sleeps, also not when it has seen a longer one
    /// before: a read that ends too late brings its keepalive too late. And it must
    /// come to an end with a call that stays.
    #[test]
    fn a_call_is_left_alone_until_its_end_and_cancelled_so_many_times() {
        let mut state = State {
            call: None,
            shortest: 3 * SECOND,
            longest: 5 * SECOND,
            cancels: 2,
            closed: false,
        };
        assert_eq!(state.look(SECOND), Look::Sleep(3 * SECOND));
        state.call = Some(Call {
            began: SECOND,
            limit: 5 * SECOND,
            cancels: 0,
        });
        assert_eq!(state.look(2 * SECOND), Look::Sleep(3 * SECOND));
        assert_eq!(state.look(5 * SECOND), Look::Sleep(SECOND));
        for _ in 0..2 {
            assert_eq!(state.look(6 * SECOND), Look::Cancel);
        }
        assert_eq!(state.look(6 * SECOND), Look::GiveUp);
    }

    /// WHY: a read is cancelled long before `--timeout` has passed, only to send a
    /// keepalive. A client that is quiet but alive must not be lost because the
    /// system does not obey.
    #[test]
    fn a_read_that_cannot_be_cancelled_gets_the_whole_timeout() {
        let mut state = State {
            call: Some(Call {
                began: SECOND,
                limit: 3 * SECOND,
                cancels: 0,
            }),
            shortest: 3 * SECOND,
            longest: 5 * SECOND,
            cancels: 2,
            closed: false,
        };
        for _ in 0..9 {
            assert_eq!(state.look(5 * SECOND), Look::Cancel);
        }
        assert_eq!(state.look(6 * SECOND), Look::GiveUp);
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
            pace.record(SMALL_WRITE, 2 * SECOND, limit);
        }
        assert_eq!(pace.share(WHOLE), WHOLE);
        pace.record(WHOLE, 3 * SECOND, limit);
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
        let mut t = over_files(input, output, Some(SHORT), never).unwrap();
        assert_eq!(t.try_read(&mut [0; 8]).unwrap(), None);
        // Nobody reads, so the pipe is full at some time.
        let error = loop {
            if let Err(error) = t.try_write(&[7; SMALL_WRITE]) {
                break error;
            }
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// WHY: nobody writes down whether this call waits when it meets a call on a
    /// handle that was opened for synchronous use. If it did, `--timeout` would hang
    /// with it.
    #[cfg(windows)]
    #[test]
    fn a_cancel_by_file_returns_and_ends_a_synchronous_read() {
        use std::os::windows::io::OwnedHandle;

        let (input, _client_writes) = io::pipe().unwrap();
        let mut input = File::from(OwnedHandle::from(input));
        let same = input.try_clone().unwrap();
        let reader = thread::spawn(move || input.read(&mut [0; 8]));
        while !reader.is_finished() {
            cancel_calls_on(&same);
            thread::sleep(CANCEL_AGAIN);
        }
        let error = reader.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
