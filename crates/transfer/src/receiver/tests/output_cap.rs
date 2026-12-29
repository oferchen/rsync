//! How much unsent output holds the next request back.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::ReceiverContext;
use super::support::{test_config, test_handshake};

/// WHY: rsync's generator stops at 64 KiB of unsent output. A smaller limit would
/// leave the sender idle between requests, a larger one costs memory for nothing.
#[test]
fn the_output_is_full_at_the_size_of_the_output_buffer_of_rsync() {
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), test_config());
    assert!(!ctx.output_is_full(), "without a connection nothing waits");
    let unsent = Arc::new(AtomicUsize::new(64 * 1024 - 1));
    ctx.set_unsent_output(Arc::clone(&unsent));
    assert!(!ctx.output_is_full());
    unsent.store(64 * 1024, Ordering::Relaxed);
    assert!(ctx.output_is_full());
}
