//! The queue from the SSH bridge to the transfer.
//!
//! One bridge thread carries both directions of a connection, so while it waits
//! for the transfer to take something, it sends nothing either.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::time::Duration;

use bytes::Bytes;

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
    /// The bridge waits once a few packets are unread. For a pull: the server's
    /// file data must not collect in memory.
    Wait,
    /// The bridge goes on, and ends the connection beyond this many bytes. For a
    /// push: the transfer may be waiting for its own data to leave, and reads
    /// nothing until then.
    ///
    /// upstream: io.c `perform_io()` goes on reading while it waits to write.
    KeepUpTo(usize),
}

/// Why the queue did not take a packet.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refused {
    /// The transfer reads no more.
    NoReader,
    /// The packet passes the limit of [`UnreadInput::KeepUpTo`].
    LimitPassed,
}

enum Queue {
    Waiting(SyncSender<Bytes>),
    Growing(Sender<Bytes>),
}

/// The count both ends of the queue share.
struct Unread {
    bytes: AtomicUsize,
    limit: usize,
    limit_passed: AtomicBool,
}

/// The bridge's end of the queue.
pub(super) struct InputSender {
    queue: Queue,
    unread: Arc<Unread>,
}

/// The transfer's end of the queue.
pub(super) struct InputReceiver {
    queue: Receiver<Bytes>,
    unread: Arc<Unread>,
}

/// Creates the queue.
pub(super) fn input_queue(policy: UnreadInput) -> (InputSender, InputReceiver) {
    let (sender, receiver, limit) = match policy {
        UnreadInput::Wait => {
            let (sender, receiver) = sync_channel(DEFAULT_CHANNEL_CAPACITY);
            (Queue::Waiting(sender), receiver, usize::MAX)
        }
        UnreadInput::KeepUpTo(limit) => {
            let (sender, receiver) = channel();
            (Queue::Growing(sender), receiver, limit)
        }
    };
    let unread = Arc::new(Unread {
        bytes: AtomicUsize::new(0),
        limit,
        limit_passed: AtomicBool::new(false),
    });
    (
        InputSender {
            queue: sender,
            unread: Arc::clone(&unread),
        },
        InputReceiver {
            queue: receiver,
            unread,
        },
    )
}

fn cost(data: &Bytes) -> usize {
    data.len() + PACKET_COST
}

impl InputSender {
    /// Hands on one packet. Under [`UnreadInput::Wait`] this blocks while the queue
    /// is full.
    pub(super) fn put(&self, data: Bytes) -> Result<(), Refused> {
        let cost = cost(&data);
        let before = self.unread.bytes.fetch_add(cost, Ordering::Relaxed);
        if before.saturating_add(cost) > self.unread.limit {
            // The reader looks at this once the queue is closed, which orders it.
            self.unread.limit_passed.store(true, Ordering::Release);
            return Err(Refused::LimitPassed);
        }
        let sent = match &self.queue {
            Queue::Waiting(queue) => queue.send(data),
            Queue::Growing(queue) => queue.send(data),
        };
        sent.map_err(|_| Refused::NoReader)
    }
}

impl InputReceiver {
    /// Waits for the next packet; `None` once the bridge has ended.
    pub(super) fn take(&self) -> Option<Bytes> {
        let data = self.queue.recv().ok()?;
        self.uncount(&data);
        Some(data)
    }

    /// [`Self::take`], but waits no longer than `budget`.
    pub(super) fn take_within(&self, budget: Duration) -> Result<Bytes, RecvTimeoutError> {
        let data = self.queue.recv_timeout(budget)?;
        self.uncount(&data);
        Ok(data)
    }

    fn uncount(&self, data: &Bytes) {
        self.unread.bytes.fetch_sub(cost(data), Ordering::Relaxed);
    }

    /// The error of a connection that ended at the limit.
    pub(super) fn limit_error(&self) -> Option<io::Error> {
        self.unread.limit_passed.load(Ordering::Acquire).then(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the server sent more than {} bytes ahead of what was read",
                    self.unread.limit
                ),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::TrySendError;

    use super::*;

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
            assert_eq!(receiver.take(), Some(packet()));
            assert_eq!(receiver.take_within(Duration::ZERO), Ok(packet()));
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
    /// leave whole files in memory.
    #[test]
    fn a_pull_leaves_room_for_a_few_packets_only() {
        let (sender, _receiver) = input_queue(UnreadInput::Wait);
        for _ in 0..DEFAULT_CHANNEL_CAPACITY {
            sender.put(packet()).expect("within the capacity");
        }
        let Queue::Waiting(queue) = &sender.queue else {
            panic!("a pull waits");
        };
        assert!(matches!(
            queue.try_send(packet()),
            Err(TrySendError::Full(_))
        ));
    }
}
