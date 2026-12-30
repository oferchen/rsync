//! Tells whether a wait that brought nothing can be used to judge a timeout.
//!
//! A process that was stopped, or whose machine was suspended, wakes up to a
//! clock that says that its peer has been silent for too long. What the peer has
//! sent may be waiting, but in the hands of another thread or process that has
//! not run yet either. Whoever judges the time at once then ends a healthy
//! connection.
//!
//! upstream: none. rsync polls the descriptor itself, so the kernel has the data
//! ready before the time is looked at.

use std::time::Duration;

/// How much longer than asked a wait may take and still count as punctual.
const PUNCTUAL: Duration = Duration::from_millis(100);

/// Forgives a wait that ended late, but never two in a row, so that a machine
/// that is always late still finds a dead peer.
#[derive(Debug, Default)]
pub struct LateWaits {
    forgiven: bool,
}

impl LateWaits {
    /// Whether the time must not be judged after a wait that was to end within
    /// `bound` and `took` this long. The caller waits once more instead.
    pub fn forgive(&mut self, bound: Duration, took: Duration) -> bool {
        self.forgiven = !self.forgiven && took >= bound.saturating_add(PUNCTUAL);
        self.forgiven
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WHY: a wait that ended in time says that the peer is silent, and a timeout
    /// that is put off then would come later than the user asked.
    #[test]
    fn a_punctual_wait_is_never_forgiven() {
        let mut waits = LateWaits::default();
        let bound = Duration::from_secs(3);
        for took in [Duration::ZERO, bound, bound + Duration::from_millis(99)] {
            assert!(!waits.forgive(bound, took), "{took:?}");
        }
    }

    /// WHY: after a stop the peer gets one more wait. If every late wait were
    /// forgiven, an overloaded machine would never give up a dead peer.
    #[test]
    fn a_late_wait_is_forgiven_but_not_two_in_a_row() {
        let mut waits = LateWaits::default();
        let bound = Duration::from_secs(3);
        let late = Duration::from_secs(20);
        assert!(waits.forgive(bound, late));
        assert!(!waits.forgive(bound, late));
        assert!(waits.forgive(bound, late), "a later stop counts again");
    }
}
