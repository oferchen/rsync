//! What the SSH bridge and the transfer share.
//!
//! The bridge runs on a thread of its own and never waits for the transfer. The
//! transfer waits for the bridge with one condition variable for both directions,
//! so that a wait for room also sees input, and ends when its time is over.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Notify;

use super::sync_bridge::DEFAULT_CHANNEL_CAPACITY;

/// The most a server may send ahead of what a push has read.
///
/// Only requests and messages come in on a push: 100,000 deleted names are about
/// 11 MB.
pub const PUSH_UNREAD_LIMIT: usize = 256 * 1024 * 1024;

/// What each packet counts next to its data, so that very small ones cannot use
/// much more memory than the limit says.
const PACKET_COST: usize = 256;

/// What happens to input that the transfer has not read yet.
#[derive(Clone, Copy, Debug)]
pub enum UnreadInput {
    /// The bridge takes no more once a few packets are unread. For a pull: the
    /// server's file data must not collect in memory.
    Wait,
    /// The bridge goes on, and ends the connection beyond this many bytes. For a
    /// push: the transfer may be waiting for its own data to leave, and reads
    /// nothing until then.
    ///
    /// upstream: io.c `perform_io()` goes on reading while it waits to write.
    KeepUpTo(usize),
}

/// Why the input queue did not take a packet.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refused {
    /// The transfer reads no more.
    NoReader,
    /// The packet passes the limit of [`UnreadInput::KeepUpTo`].
    LimitPassed,
}

/// The next piece of input.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Input {
    Packet(Bytes),
    /// Nothing yet.
    Pending,
    /// Nothing more: the server has closed its output, or the bridge has ended.
    End,
}

#[derive(Default)]
struct State {
    input: VecDeque<Bytes>,
    /// What `input` counts for the limit.
    unread: usize,
    no_more_input: bool,
    no_reader: bool,
    limit_passed: bool,
    woken: bool,
}

struct Shared {
    state: Mutex<State>,
    /// The transfer waits here for any change.
    changed: Condvar,
    /// The bridge waits here for room in a full input queue.
    room: Notify,
    policy: UnreadInput,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Wakes the transfer from a wait.
#[derive(Clone)]
pub struct LinkWaker(Arc<Shared>);

impl LinkWaker {
    /// Ends the current wait, or the next one, as a signal ends a system call. For
    /// a shutdown request that another thread has taken.
    pub fn interrupt(&self) {
        self.0.lock().woken = true;
        self.0.changed.notify_all();
    }

    /// Makes a wait look again, after a change that is not in the shared state.
    pub(super) fn look_again(&self) {
        // Taking the lock orders this behind the look of a wait that is about to
        // sleep.
        drop(self.0.lock());
        self.0.changed.notify_all();
    }
}

/// The bridge's end of the input queue. Dropping it ends the input.
pub(super) struct InputSender(Arc<Shared>);

/// The transfer's end of the input queue.
pub(super) struct InputReceiver(Arc<Shared>);

/// Creates the input queue.
pub(super) fn input_queue(policy: UnreadInput) -> (InputSender, InputReceiver) {
    let shared = Arc::new(Shared {
        state: Mutex::default(),
        changed: Condvar::new(),
        room: Notify::new(),
        policy,
    });
    (InputSender(Arc::clone(&shared)), InputReceiver(shared))
}

fn cost(data: &Bytes) -> usize {
    data.len() + PACKET_COST
}

impl InputSender {
    /// A handle that makes the transfer look again.
    pub(super) fn waker(&self) -> LinkWaker {
        LinkWaker(Arc::clone(&self.0))
    }

    /// Whether the bridge should take another packet from the server.
    pub(super) fn has_room(&self) -> bool {
        match self.0.policy {
            UnreadInput::Wait => self.0.lock().input.len() < DEFAULT_CHANNEL_CAPACITY,
            UnreadInput::KeepUpTo(_) => true,
        }
    }

    /// Waits until the transfer has taken a packet, or has done so since the last
    /// call.
    pub(super) async fn taken(&self) {
        self.0.room.notified().await;
    }

    /// Hands on one packet, without waiting. Under [`UnreadInput::Wait`] only when
    /// it [`Self::has_room`]: that is all that bounds the file data of a pull.
    pub(super) fn put(&self, data: Bytes) -> Result<(), Refused> {
        let mut state = self.0.lock();
        if state.no_reader {
            return Err(Refused::NoReader);
        }
        debug_assert!(
            matches!(self.0.policy, UnreadInput::KeepUpTo(_))
                || state.input.len() < DEFAULT_CHANNEL_CAPACITY,
            "a packet without room"
        );
        let unread = state.unread.saturating_add(cost(&data));
        if let UnreadInput::KeepUpTo(limit) = self.0.policy
            && unread > limit
        {
            state.limit_passed = true;
            return Err(Refused::LimitPassed);
        }
        state.unread = unread;
        state.input.push_back(data);
        drop(state);
        self.0.changed.notify_all();
        Ok(())
    }
}

impl Drop for InputSender {
    fn drop(&mut self) {
        self.0.lock().no_more_input = true;
        self.0.changed.notify_all();
    }
}

impl InputReceiver {
    /// The next packet, if there is one.
    pub(super) fn try_take(&self) -> Input {
        let mut state = self.0.lock();
        let Some(data) = state.input.pop_front() else {
            return if state.no_more_input {
                Input::End
            } else {
                Input::Pending
            };
        };
        state.unread -= cost(&data);
        drop(state);
        self.0.room.notify_one();
        Input::Packet(data)
    }

    /// Whether [`Self::try_take`] has something other than [`Input::Pending`].
    fn is_ready(state: &State) -> bool {
        !state.input.is_empty() || state.no_more_input
    }

    /// Waits for input, no longer than `budget`; `Pending` when the time is over.
    pub(super) fn take(&self, budget: Duration) -> Input {
        drop(self.sleep(Some(budget), Self::is_ready));
        self.try_take()
    }

    /// Waits until there is input (when `input`), `room` says so, or `budget` is
    /// over. Returns whether there is input.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::Interrupted`] after [`LinkWaker::interrupt`].
    pub(super) fn wait(
        &self,
        input: bool,
        room: impl Fn() -> bool,
        budget: Option<Duration>,
    ) -> io::Result<bool> {
        let mut state = self.sleep(budget, |state| {
            state.woken || room() || (input && Self::is_ready(state))
        });
        if std::mem::take(&mut state.woken) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(input && Self::is_ready(&state))
    }

    fn sleep(
        &self,
        budget: Option<Duration>,
        awake: impl Fn(&State) -> bool,
    ) -> MutexGuard<'_, State> {
        let state = self.0.lock();
        let asleep = |state: &mut State| !awake(state);
        match budget {
            Some(budget) => {
                self.0
                    .changed
                    .wait_timeout_while(state, budget, asleep)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => self
                .0
                .changed
                .wait_while(state, asleep)
                .unwrap_or_else(PoisonError::into_inner),
        }
    }

    /// A handle that ends the waits here from another thread.
    pub(super) fn waker(&self) -> LinkWaker {
        LinkWaker(Arc::clone(&self.0))
    }

    /// The error of a connection that ended at the limit.
    pub(super) fn limit_error(&self) -> Option<io::Error> {
        let UnreadInput::KeepUpTo(limit) = self.0.policy else {
            return None;
        };
        self.0.lock().limit_passed.then(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the server sent more than {limit} bytes ahead of what was read"),
            )
        })
    }
}

impl Drop for InputReceiver {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.no_reader = true;
        state.input.clear();
        drop(state);
        self.0.room.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Far longer than any wait here takes, so that a lost wake-up fails its test.
    const LONG: Duration = Duration::from_secs(30);

    fn packet() -> Bytes {
        Bytes::from_static(&[7; 100])
    }

    /// WHY: a server may send any amount over a run, as long as it is read. Only
    /// what waits in memory counts.
    #[test]
    fn read_packets_no_longer_count() {
        let limit = 2 * cost(&packet());
        let (sender, receiver) = input_queue(UnreadInput::KeepUpTo(limit));
        for _ in 0..50 {
            sender.put(packet()).expect("one packet is unread");
            sender.put(packet()).expect("two packets are unread");
            assert_eq!(receiver.try_take(), Input::Packet(packet()));
            assert_eq!(receiver.take(Duration::ZERO), Input::Packet(packet()));
        }
        assert!(receiver.limit_error().is_none());
    }

    /// WHY: a server that sends without end would otherwise use up the memory, with
    /// empty packets as well as with full ones.
    #[test]
    fn a_packet_beyond_the_limit_is_refused() {
        for packet in [packet(), Bytes::new()] {
            let limit = 3 * cost(&packet);
            let (sender, receiver) = input_queue(UnreadInput::KeepUpTo(limit));
            for _ in 0..3 {
                sender.put(packet.clone()).expect("within the limit");
            }
            assert!(receiver.limit_error().is_none());
            assert_eq!(sender.put(packet), Err(Refused::LimitPassed));
            let error = receiver.limit_error().expect("the reason is kept");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    /// WHY: on a pull the queue holds file data. Without a bound a slow disk would
    /// leave whole files in memory. A packet that was read makes room again.
    #[tokio::test]
    async fn a_pull_leaves_room_for_a_few_packets_only() {
        let (sender, receiver) = input_queue(UnreadInput::Wait);
        for _ in 0..DEFAULT_CHANNEL_CAPACITY {
            assert!(sender.has_room());
            sender.put(packet()).expect("the reader is there");
        }
        assert!(!sender.has_room());
        assert_eq!(receiver.try_take(), Input::Packet(packet()));
        tokio::time::timeout(LONG, sender.taken())
            .await
            .expect("the bridge is told");
        assert!(sender.has_room());
    }

    /// WHY: a blocked write must notice input, which --timeout counts as activity,
    /// and a silent server must not hold the transfer longer than asked. A wait for
    /// room alone may not report input, or the caller would wait in a circle.
    #[test]
    fn a_wait_ends_for_what_it_was_asked_for() {
        let now = Some(Duration::ZERO);
        let (sender, receiver) = input_queue(UnreadInput::Wait);
        assert!(!receiver.wait(true, || false, now).unwrap(), "nothing yet");
        assert!(!receiver.wait(true, || true, None).unwrap(), "only room");

        sender.put(packet()).unwrap();
        assert!(receiver.wait(true, || false, None).unwrap(), "input");
        assert!(!receiver.wait(false, || false, now).unwrap(), "not asked");

        assert_eq!(receiver.try_take(), Input::Packet(packet()));
        drop(sender);
        assert!(receiver.wait(true, || false, None).unwrap(), "the end");
        assert_eq!(receiver.try_take(), Input::End);
    }

    /// WHY: a user who presses Ctrl-C while the server is silent must not have to
    /// wait for it. The request may arrive before the wait begins.
    #[test]
    fn an_interrupt_ends_one_wait() {
        let (_sender, receiver) = input_queue(UnreadInput::Wait);
        receiver.waker().interrupt();
        let now = Some(Duration::ZERO);
        let ended = receiver.wait(true, || false, now).unwrap_err();
        assert_eq!(ended.kind(), io::ErrorKind::Interrupted);
        assert!(!receiver.wait(true, || false, now).unwrap());
    }

    /// WHY: the change that makes room is outside the shared state. A wait that was
    /// not told would sleep on although it could write.
    #[test]
    fn a_wait_for_room_looks_again_when_told() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc::channel;

        let (_sender, receiver) = input_queue(UnreadInput::Wait);
        let waker = receiver.waker();
        let has_room = Arc::new(AtomicBool::new(false));
        let (looked, first_look) = channel();
        let (done, outcome) = channel();
        let seen = Arc::clone(&has_room);
        std::thread::spawn(move || {
            let room = || {
                let _ = looked.send(());
                seen.load(Ordering::Relaxed)
            };
            let _ = done.send(receiver.wait(false, room, None).is_ok());
        });

        // The look happens under the lock, so the wake-up cannot come before the
        // wait sleeps.
        first_look.recv_timeout(LONG).expect("the wait begins");
        has_room.store(true, Ordering::Relaxed);
        waker.look_again();
        assert_eq!(outcome.recv_timeout(LONG), Ok(true), "the wait ends");
    }
}
