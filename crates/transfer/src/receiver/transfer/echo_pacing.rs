//! How far a dry run's rows may run ahead of the sender's answers.
//!
//! Upstream's generator writes its rows and the `NDX_DONE` after them without
//! waiting (generator.c:2917-2919); a second process, the receiver, reads the
//! sender's echoes as they come. A sender may rely on that: openrsync, the
//! stock rsync of macOS, answers a row only once it has read the next one or
//! that `NDX_DONE`. This side is one process, so it leaves a few echoes unread
//! and never waits for the newest one.

use std::collections::VecDeque;

/// Bytes of rows that may stay unanswered: what every pipe and socket holds on
/// Linux, less room for the phase-ending `NDX_DONE`. The smallest buffers of
/// macOS and Windows have not been checked.
///
/// A client writes nothing else here but keepalives, which are counted, so its
/// writes never wait for the sender. A server also sends messages of any
/// length; there the client's echoes, no longer than their rows and frame
/// headers, fit into the way back, so the client goes on reading.
const WINDOW: usize = 4096 - 16;

/// Size of a multiplex frame header, and of an empty keepalive frame.
pub(super) const FRAME_HEADER: usize = 4;

/// The rows written and not yet answered, against [`WINDOW`].
#[derive(Default)]
pub(super) struct EchoPacing {
    /// Bytes of each unanswered row, oldest first.
    costs: VecDeque<usize>,
    /// Sum of `costs`.
    unanswered: usize,
    /// Bytes written since the last row that the next row accounts for.
    pending: usize,
}

impl EchoPacing {
    /// Whether answers must be read before a row of `len` bytes goes out.
    /// Never when only the newest row is unanswered: its answer may wait for
    /// the row that is about to go out.
    pub(super) fn is_full(&self, len: usize) -> bool {
        self.costs.len() > 1 && self.unanswered + self.pending + FRAME_HEADER + len > WINDOW
    }

    /// Whether to read another answer once the window was full: until half of
    /// it is free, so that the rows go out in groups and not one by one.
    pub(super) fn must_drain(&self, len: usize) -> bool {
        self.is_full(len) || (self.costs.len() > 1 && self.unanswered > WINDOW / 2)
    }

    /// Records `bytes` written ahead of the next row.
    pub(super) const fn wrote(&mut self, bytes: usize) {
        self.pending += bytes;
    }

    /// Records a row of `len` bytes.
    pub(super) fn sent_row(&mut self, len: usize) {
        let cost = std::mem::take(&mut self.pending) + FRAME_HEADER + len;
        self.unanswered += cost;
        self.costs.push_back(cost);
    }

    /// Records the answer to the oldest row, which proves that the peer has
    /// read everything up to and including that row.
    pub(super) fn answered(&mut self) {
        self.unanswered -= self.costs.pop_front().unwrap_or(0);
    }

    /// Rows written and not yet answered.
    pub(super) fn rows(&self) -> usize {
        self.costs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: usize = 6;

    /// WHY: everything unanswered must fit into the smallest pipe buffer, or a
    /// write could block while the peer waits for its answers to be read.
    #[test]
    fn at_most_the_window_stays_unanswered() {
        let mut pacing = EchoPacing::default();
        while !pacing.is_full(ROW) {
            pacing.sent_row(ROW);
        }
        assert_eq!(pacing.rows(), WINDOW / (ROW + FRAME_HEADER));
        pacing.answered();
        assert!(!pacing.is_full(ROW), "one answer makes room for one row");
        pacing.sent_row(ROW);
        assert!(pacing.is_full(ROW));
    }

    /// WHY: with room for one row at a time, every row would be a write of its
    /// own for the rest of the run.
    #[test]
    fn a_full_window_is_drained_to_its_half() {
        let mut pacing = EchoPacing::default();
        while !pacing.is_full(ROW) {
            pacing.sent_row(ROW);
        }
        let full = pacing.rows();
        while pacing.must_drain(ROW) {
            pacing.answered();
        }
        assert_eq!(pacing.rows(), full / 2);
    }

    /// WHY: keepalives fill the same pipe as the rows, and only the answer to
    /// the row after them proves that they were read.
    #[test]
    fn keepalives_count_until_the_next_row_is_answered() {
        let mut pacing = EchoPacing::default();
        pacing.sent_row(ROW);
        pacing.wrote(WINDOW - 3 * (ROW + FRAME_HEADER));
        pacing.sent_row(ROW);
        assert!(!pacing.is_full(ROW));
        pacing.sent_row(ROW);
        assert!(pacing.is_full(ROW));
        pacing.answered();
        pacing.sent_row(ROW);
        assert!(pacing.is_full(ROW), "the keepalives are still unanswered");
        pacing.answered();
        assert!(!pacing.is_full(WINDOW / 2));
    }

    /// WHY: openrsync answers the newest row only when the next one arrives, so
    /// a wait for it would never end.
    #[test]
    fn the_answer_to_the_newest_row_is_never_awaited() {
        let mut pacing = EchoPacing::default();
        pacing.wrote(2 * WINDOW);
        pacing.sent_row(ROW);
        assert!(!pacing.is_full(ROW));
        pacing.sent_row(ROW);
        assert!(pacing.is_full(ROW), "the older row has its answer coming");
        pacing.answered();
        assert!(!pacing.is_full(ROW));
    }
}
