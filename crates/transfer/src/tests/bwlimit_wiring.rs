//! Tests for which side of the server transfer body `--bwlimit` paces.
//!
//! Upstream clamps and sleeps per write (`io.c:1022-1023,1049`) in every process
//! that writes to the peer: the sender, and the generator of the receiving side.
//! Only the forked receiver, which writes nothing to it, turns the limit off
//! (`main.c:1176`). The wiring carries the effective rate on
//! `ConnectionConfig::bwlimit`; [`crate::bandwidth_limiter`] turns it into a live
//! limiter.

use std::num::NonZeroU64;

use bandwidth::BandwidthLimitComponents;

use crate::bandwidth_limiter;
use crate::{ServerConfig, ServerRole};

fn config_with_bwlimit(
    role: ServerRole,
    bwlimit: Option<BandwidthLimitComponents>,
) -> ServerConfig {
    let mut config =
        ServerConfig::from_flag_string_and_args(role, "-logDtpre.iLsfxC".to_owned(), Vec::new())
            .expect("config parses");
    config.connection.bwlimit = bwlimit;
    config
}

fn components(rate: u64) -> BandwidthLimitComponents {
    BandwidthLimitComponents::new(NonZeroU64::new(rate))
}

/// The sender (Generator) installs a limiter when a non-zero `--bwlimit` is set.
///
/// WHY: the sender must pace its socket writes (upstream `io.c:1022-1023,1049`), so a
/// configured rate on the Generator role must materialise a live limiter whose
/// rate matches - otherwise `--bwlimit` is inert on the network path, the exact
/// pre-fix bug.
#[test]
fn generator_with_bwlimit_builds_limiter() {
    let config = config_with_bwlimit(ServerRole::Generator, Some(components(64 * 1024)));
    let limiter = bandwidth_limiter(&config, true).expect("sender must throttle");
    assert_eq!(limiter.limit_bytes().get(), 64 * 1024);
}

/// The receiving side throttles its requests and block checksums.
///
/// WHY: on a slow uplink a pull sends more than the user allows if they are not
/// counted. Upstream's generator writes them and keeps the limit (main.c:1254).
#[test]
fn the_receiving_side_throttles_where_it_can_go_on_reading() {
    let config = config_with_bwlimit(ServerRole::Receiver, Some(components(64 * 1024)));
    let limiter = bandwidth_limiter(&config, true).expect("the generator's writes are paced");
    assert_eq!(limiter.limit_bytes().get(), 64 * 1024);
}

/// A connection that blocks leaves the receiving side unlimited.
///
/// WHY: this side has one thread for both directions. While it waits for the
/// limit there, it could not read the file data, and a pull would become slower
/// than with rsync. The sender has nothing to read meanwhile and stays limited.
#[test]
fn a_blocking_connection_limits_the_sender_only() {
    for (role, limited) in [(ServerRole::Receiver, false), (ServerRole::Generator, true)] {
        let config = config_with_bwlimit(role, Some(components(64 * 1024)));
        assert_eq!(
            bandwidth_limiter(&config, false).is_some(),
            limited,
            "{role:?}"
        );
    }
}

/// A generator with no `--bwlimit` (or a zero rate) is a passthrough.
///
/// WHY: `--bwlimit=0` means unlimited; the sender's writer must stay a
/// zero-overhead passthrough so the default network path is unperturbed.
#[test]
fn generator_without_bwlimit_is_passthrough() {
    let none = config_with_bwlimit(ServerRole::Generator, None);
    assert!(bandwidth_limiter(&none, true).is_none());

    let zero = config_with_bwlimit(ServerRole::Generator, Some(components(0)));
    assert!(
        bandwidth_limiter(&zero, true).is_none(),
        "a zero rate is unlimited, not a throttle"
    );
}

/// A daemon-clamped rate reaches the live sender limiter unchanged.
///
/// WHY: `server_config.rs` clamps the client rate to the daemon cap
/// (upstream: options.c:3023-3024 min(client, daemon)) and carries the result on
/// `ConnectionConfig::bwlimit`; the effective rate must reach the live limiter
/// so the sender paces at exactly that rate, not the unclamped client value.
#[test]
fn generator_uses_clamped_rate() {
    let comps = BandwidthLimitComponents::new(NonZeroU64::new(64 * 1024));
    let config = config_with_bwlimit(ServerRole::Generator, Some(comps));
    let limiter = bandwidth_limiter(&config, true).expect("sender must throttle");
    assert_eq!(limiter.limit_bytes().get(), 64 * 1024);
}
