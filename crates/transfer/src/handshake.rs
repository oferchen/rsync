#![deny(unsafe_code)]
//! Server-side protocol handshake utilities.
//!
//! The rsync protocol begins with a version exchange where both sides advertise
//! their supported protocol versions and negotiate a common version to use.
//!
//! For server mode (invoked via `--server`), the sequence is:
//! 1. Write our maximum protocol version to stdout (upstream: compat.c:613)
//! 2. Read the remote's protocol version from stdin (upstream: compat.c:613)
//! 3. Negotiate to the highest mutually supported version
//! 4. Proceed with the negotiated protocol version
//!
//! Both sides write before reading to avoid deadlock when both ends are the
//! same implementation.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::Arc;

use protocol::{
    CompatibilityFlags, NegotiationResult, ProtocolVersion, check_sub_protocol,
    get_subprotocol_version, select_highest_mutual,
};

/// The half of the protocol-version exchange that failed.
///
/// upstream: compat.c:612-613 setup_protocol() - `write_int(f_out,
/// protocol_version)` then `remote_protocol = read_int(f_in)`. Buffered I/O
/// has not started, so both go through io.c safe_write()/safe_read(), whose
/// diagnostics name the step and the 4-byte length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionExchangeStep {
    /// Writing our protocol version failed.
    Write,
    /// Reading the peer's protocol version failed or hit end of stream.
    Read,
}

/// An I/O failure of the protocol-version exchange, tagged with its step.
///
/// Carried inside the returned [`io::Error`], which keeps the source's
/// [`io::ErrorKind`], so callers that only test the kind are unaffected.
/// [`crate::error::rerr_for_io_error`] grades it `RERR_STREAMIO`: every
/// safe_write()/safe_read() failure and whine_about_eof() exit with it
/// (io.c:305-309, io.c:407-411, io.c:362-364), whatever the errno. Only a
/// timeout is `RERR_TIMEOUT` here too (io.c check_timeout()).
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct VersionExchangeError {
    step: VersionExchangeStep,
    #[source]
    source: io::Error,
}

impl VersionExchangeError {
    /// Bytes each step moves: one little-endian `int` (io.c write_int/read_int).
    pub const LEN: usize = 4;

    /// The step that failed.
    #[must_use]
    pub const fn step(&self) -> VersionExchangeStep {
        self.step
    }

    /// The underlying I/O error.
    #[must_use]
    pub const fn source_error(&self) -> &io::Error {
        &self.source
    }

    /// Finds the tag on an error returned by the version exchange.
    #[must_use]
    pub fn of(error: &io::Error) -> Option<&Self> {
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<Self>())
    }

    fn wrap(step: VersionExchangeStep, source: io::Error) -> io::Error {
        io::Error::new(source.kind(), Self { step, source })
    }
}

/// Re-applies an adopted daemon `MSG_IO_TIMEOUT` to the live client socket.
///
/// Upstream `io.c:set_io_timeout` updates the global `io_timeout` so the select
/// loop's stall detection changes immediately after the client adopts a
/// daemon-advertised timeout (upstream: `io.c:1862-1879` `read_a_msg()` case
/// `MSG_IO_TIMEOUT`). The oc client has no global; instead the daemon-pull path
/// installs this hook, which re-applies the adopted value to the socket's read
/// and write timeouts. Only the client receiver of a daemon transfer installs
/// one - every other path leaves it `None`, so the default transfer performs no
/// re-apply and stays wire-identical.
///
/// The wrapped closure takes the adopted timeout in whole seconds (`0` clears
/// the timeout, i.e. infinite) and is best-effort: a transport without a socket
/// timeout (a connect-program pipe) installs no hook at all.
#[derive(Clone)]
pub struct IoTimeoutReapply(pub Arc<dyn Fn(u32) -> io::Result<()> + Send + Sync>);

impl std::fmt::Debug for IoTimeoutReapply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IoTimeoutReapply(<fn>)")
    }
}

impl IoTimeoutReapply {
    /// Re-applies `secs` as the live socket's read and write I/O timeout.
    ///
    /// upstream: `io.c:1380` `set_io_timeout()`.
    pub fn apply(&self, secs: u32) -> io::Result<()> {
        (self.0)(secs)
    }
}

/// Result of a successful server-side handshake.
#[derive(Debug, Clone)]
pub struct HandshakeResult {
    /// The negotiated protocol version.
    pub protocol: ProtocolVersion,
    /// Any bytes that were buffered during version detection.
    pub buffered: Vec<u8>,
    /// Whether compatibility flags have already been exchanged on the raw stream.
    /// When true, setup_protocol() should skip the compat flags exchange.
    pub compat_exchanged: bool,
    /// Client arguments for daemon mode (includes -e option with capabilities).
    /// None for SSH mode.
    pub client_args: Option<Vec<String>>,
    /// I/O timeout value in seconds for daemon mode.
    /// When Some(_), daemon mode should send MSG_IO_TIMEOUT for protocol >= 31.
    /// None for SSH mode or when no timeout is configured.
    pub io_timeout: Option<u64>,
    /// Negotiated checksum and compression algorithms from Protocol 30+ capability negotiation.
    /// None for protocols < 30 or when negotiation was skipped.
    pub negotiated_algorithms: Option<NegotiationResult>,
    /// Compatibility flags exchanged during protocol setup.
    /// None for protocols < 30 or when compat exchange was skipped.
    pub compat_flags: Option<CompatibilityFlags>,
    /// Checksum seed for XXHash algorithms.
    /// Generated during setup_protocol() and used when creating XXHash instances.
    pub checksum_seed: i32,
}

/// Performs the server-side protocol version handshake.
///
/// This writes our maximum protocol version, reads the remote's version, and
/// negotiates the highest common version. Returns the negotiated version.
///
/// # Protocol
///
/// Each side sends a 4-byte binary version advertisement:
/// - Byte 0: Protocol version (e.g., 32)
/// - Byte 1: Protocol sub-version (usually 0)
/// - Bytes 2-3: Reserved/compatibility flags
pub fn perform_handshake(
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
) -> io::Result<HandshakeResult> {
    perform_handshake_with_max(stdin, stdout, ProtocolVersion::NEWEST)
}

/// Performs the server-side version handshake, reconciling a pre-release peer's
/// subprotocol before advertising our protocol version.
///
/// upstream: compat.c:608-610 `setup_protocol()` - on the server side of a
/// non-local (remote-shell) transfer the server runs `check_sub_protocol()`
/// (compat.c:138-165) against the client's advertised `VER.SUB` BEFORE it writes
/// its own protocol version. The client's `VER.SUB` rides its `-e` capability
/// string (`client_info = shell_cmd`, compat.c:169-170), which oc receives in the
/// compact server flag string. When both sides are final releases (subprotocol
/// 0) this is a no-op and the exchange is byte-identical to [`perform_handshake`];
/// only a pre-release peer triggers the one-step downgrade.
///
/// `client_flags` is the compact server flag string the client sent (oc's
/// equivalent of upstream `shell_cmd`). `protocol_version` is the server's own
/// starting version: [`ProtocolVersion::NEWEST`] unless the server argv carried
/// `--protocol=N` (options.c:912 binds it straight into `protocol_version`, so
/// any `int` is written verbatim and only the negotiated value is range-checked).
///
/// # Errors
///
/// A negotiated version below `MIN_PROTOCOL_VERSION` fails with upstream's
/// `--protocol must be at least 20 on the Server.` (compat.c:637-640). One in
/// `20..28` is deliberately unsupported by this build and fails with the same
/// message shape at the build's floor of 28, naming the refused version. Both
/// are protocol violations (`RERR_PROTOCOL`).
pub fn perform_server_handshake(
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    client_flags: &str,
    protocol_version: i32,
) -> io::Result<HandshakeResult> {
    let advertised = reconcile_subprotocol(protocol_version, client_flags);
    // upstream: compat.c:612 - write_int(f_out, protocol_version).
    stdout.write_all(&advertised.to_le_bytes())?;
    stdout.flush()?;

    let remote_version = read_client_version(stdin)?;
    // upstream: compat.c:614-615 - protocol_version = MIN(protocol_version,
    // remote_protocol). compat.c:642's `> PROTOCOL_VERSION` refusal cannot fire
    // here: read_client_version already clamps the peer to NEWEST.
    let negotiated = advertised.min(i32::from(remote_version.as_u8()));
    if negotiated < MIN_PROTOCOL_VERSION {
        return Err(protocol::protocol_violation(format!(
            "--protocol must be at least {MIN_PROTOCOL_VERSION} on the Server."
        )));
    }
    let protocol = u8::try_from(negotiated)
        .ok()
        .and_then(|version| ProtocolVersion::try_from(version).ok())
        .ok_or_else(|| {
            // Protocols 20..27 are valid upstream but deliberately unsupported
            // here. The refusal keeps the shape of upstream's own range check
            // (compat.c:637-640) with this build's floor, and names the cause.
            protocol::protocol_violation(format!(
                "--protocol must be at least {} on the Server \
                 (protocol version {negotiated} is not supported by this build).",
                ProtocolVersion::OLDEST.as_u8()
            ))
        })?;

    Ok(HandshakeResult {
        protocol,
        buffered: Vec::new(),
        compat_exchanged: false,
        client_args: None,
        io_timeout: None,
        negotiated_algorithms: None,
        compat_flags: None,
        checksum_seed: 0,
    })
}

/// Lowest protocol version upstream accepts after negotiation.
///
/// upstream: rsync.h:150 `MIN_PROTOCOL_VERSION 20`.
const MIN_PROTOCOL_VERSION: i32 = 20;

/// Applies upstream `check_sub_protocol()` (compat.c:138-165) to derive the
/// protocol version the server advertises after reconciling the peer's
/// pre-release `VER.SUB`.
///
/// upstream: compat.c:609-610 - the reconciliation runs against `protocol_version`
/// and lowers it by one step when the peer is a pre-release whose subprotocol is
/// incompatible with ours. A stock release peer parses to `(0, 0)` and leaves the
/// version unchanged, so the write remains wire-identical to [`perform_handshake`].
fn reconcile_subprotocol(protocol_version: i32, client_flags: &str) -> i32 {
    // A `--protocol` value outside `u8` is never a real peer's version; only a
    // pre-release peer could move it, and the range check rejects it anyway.
    let Ok(ours) = u8::try_from(protocol_version) else {
        return protocol_version;
    };
    let (their_protocol, their_sub) = crate::setup::parse_peer_subprotocol(client_flags);
    // upstream: compat.c:142 `get_subprotocol_version()` - a release oc build
    // (SUBPROTOCOL_VERSION == 0) always advertises subprotocol 0.
    let our_sub = get_subprotocol_version(ours);
    let reconciled = check_sub_protocol(ours, our_sub, their_protocol, their_sub);
    if reconciled == ours {
        return protocol_version;
    }
    // check_sub_protocol never raises the version. Clamp the (unreachable for a
    // release peer) sub-OLDEST result to the floor so the downgrade direction is
    // preserved, without ever lifting it above the version we started from.
    let floor = ProtocolVersion::OLDEST.as_u8().min(ours);
    i32::from(reconciled.max(floor))
}

/// Performs the version handshake while advertising at most `max_version`.
///
/// `max_version` caps both the version we advertise and the version we accept
/// as negotiated, mirroring the upstream `--protocol=N` flag. Upstream stores
/// the requested value in `protocol_version` (options.c:912) - already lowered
/// from the `PROTOCOL_VERSION` default - and `setup_protocol()` writes it, reads
/// the peer's version, then clamps with `protocol_version = MIN(protocol_version,
/// remote_protocol)` (compat.c:612-615). Passing `ProtocolVersion::NEWEST` (the
/// default) reproduces the uncapped behaviour.
pub fn perform_handshake_with_max(
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    max_version: ProtocolVersion,
) -> io::Result<HandshakeResult> {
    // upstream: compat.c:612-613 - write our max version first, then read.
    // Both sides do this simultaneously; reversing the order deadlocks when
    // both ends are oc-rsync (each waits for the other to write first).
    write_server_version(stdout, max_version)
        .and_then(|()| stdout.flush())
        .map_err(|e| VersionExchangeError::wrap(VersionExchangeStep::Write, e))?;

    let remote_version = read_client_version(stdin)?;

    // upstream: compat.c:627-632 setup_protocol - a remote protocol version
    // outside [MIN_PROTOCOL_VERSION, MAX_PROTOCOL_VERSION] calls
    // exit_cleanup(RERR_PROTOCOL) (exit 2), not RERR_STREAMIO (12). Tag the
    // negotiation failure so the exit-code mapper reports RERR_PROTOCOL.
    let negotiated = select_highest_mutual([remote_version]).map_err(|e| {
        protocol::protocol_violation(format!(
            "remote protocol version {} is not supported: {e}",
            remote_version.as_u8()
        ))
    })?;
    // upstream: compat.c:614-615 - protocol_version = MIN(protocol_version,
    // remote_protocol). Clamp the mutually-supported version to our advertised
    // ceiling so `--protocol=N` caps the negotiated version.
    let negotiated = negotiated.min(max_version);

    Ok(HandshakeResult {
        protocol: negotiated,
        buffered: Vec::new(),
        compat_exchanged: false,
        client_args: None,           // SSH mode doesn't have daemon client args
        io_timeout: None,            // SSH mode doesn't configure I/O timeouts
        negotiated_algorithms: None, // Will be populated by setup_protocol()
        compat_flags: None,          // Will be populated by setup_protocol()
        checksum_seed: 0,            // Will be populated by setup_protocol()
    })
}

/// Reads the client's protocol version from a 4-byte binary advertisement.
fn read_client_version(stdin: &mut dyn Read) -> io::Result<ProtocolVersion> {
    let mut buf = [0u8; VersionExchangeError::LEN];
    stdin
        .read_exact(&mut buf)
        .map_err(|e| VersionExchangeError::wrap(VersionExchangeStep::Read, e))?;

    // upstream: io.c read_int() - the version advertisement is a 4-byte
    // little-endian int, not a version byte plus padding.
    let raw_version = u32::from_le_bytes(buf);
    // upstream: compat.c:627-631 setup_protocol - an out-of-range remote
    // protocol version is a protocol incompatibility (RERR_PROTOCOL, exit 2),
    // distinct from a truncated stream (RERR_STREAMIO, exit 12). The
    // read_exact above keeps its stream-error mapping; only the version-value
    // checks are tagged as protocol violations.
    if raw_version == 0 {
        return Err(protocol::protocol_violation(
            "received invalid protocol version 0",
        ));
    }

    // upstream: compat.c:614-616 setup_protocol - `if (protocol_version >
    // remote_protocol) protocol_version = remote_protocol;`. A NEWER peer is
    // never refused: ours stands, so a remote version above NEWEST but within
    // MAX_PROTOCOL_VERSION (40, rsync.h:152) clamps to NEWEST. Only a version
    // outside [MIN, MAX] keeps the shell-clean refusal (compat.c:627-631).
    ProtocolVersion::from_peer_advertisement(raw_version)
        .map_err(|e| protocol::protocol_violation(format!("invalid protocol version: {e}")))
}

/// Writes the server's protocol version advertisement.
fn write_server_version(stdout: &mut dyn Write, version: ProtocolVersion) -> io::Result<()> {
    let mut buf = [0u8; 4];
    buf[0] = version.as_u8();
    // buf[1] = sub-version (0 for now)
    // buf[2..4] = reserved/compatibility flags
    stdout.write_all(&buf)
}

/// Performs legacy ASCII-based handshake for older protocol versions.
///
/// Some older rsync clients (protocol < 30) use an ASCII-based greeting format
/// instead of the binary handshake.
pub fn perform_legacy_handshake(
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
) -> io::Result<HandshakeResult> {
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();
    reader.read_line(&mut line)?;

    let trimmed = line.trim();
    if !trimmed.starts_with("@RSYNCD:") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected @RSYNCD: greeting, got: {trimmed}"),
        ));
    }

    let version_str = trimmed
        .strip_prefix("@RSYNCD:")
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "expected @RSYNCD: prefix in greeting",
            )
        })?
        .split_whitespace()
        .next()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "missing version in legacy greeting",
            )
        })?;

    let version_number: u32 = version_str
        .split('.')
        .next()
        .unwrap_or("0")
        .parse()
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid legacy protocol version: {version_str}"),
            )
        })?;

    // upstream: clientserver.c:269-282 exchange_protocols() - a NEWER peer is
    // not refused; `protocol_version` stays at ours (release builds have
    // SUBPROTOCOL_VERSION == 0), so an advertisement above NEWEST but within
    // MAX_PROTOCOL_VERSION (40, rsync.h:152) clamps to NEWEST. An out-of-range
    // peer protocol version is RERR_PROTOCOL (exit 2), not RERR_STREAMIO (12)
    // (upstream: compat.c:627-631 setup_protocol).
    let client_version = ProtocolVersion::from_peer_advertisement(version_number)
        .map_err(|e| protocol::protocol_violation(format!("unsupported protocol version: {e}")))?;

    let negotiated = select_highest_mutual([client_version]).map_err(|e| {
        protocol::protocol_violation(format!(
            "protocol version {version_number} is not supported: {e}"
        ))
    })?;

    let response = format!("@RSYNCD: {}.0\n", negotiated.as_u8());
    stdout.write_all(response.as_bytes())?;
    stdout.flush()?;

    Ok(HandshakeResult {
        protocol: negotiated,
        buffered: Vec::new(),
        compat_exchanged: false,
        client_args: None,           // SSH mode doesn't have daemon client args
        io_timeout: None,            // SSH mode doesn't configure I/O timeouts
        negotiated_algorithms: None, // Will be populated by setup_protocol()
        compat_flags: None,          // Will be populated by setup_protocol()
        checksum_seed: 0,            // Will be populated by setup_protocol()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const NEWEST: i32 = ProtocolVersion::NEWEST.as_u8() as i32;

    /// A peer that closed its read end makes the version write fail; the
    /// error must say it was the write, so the client reports upstream's
    /// safe_write() line and RERR_STREAMIO instead of a startup failure.
    #[test]
    fn version_write_failure_is_tagged_with_the_write_step() {
        struct ClosedPipe;
        impl Write for ClosedPipe {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let err = perform_handshake_with_max(
            &mut Cursor::new(Vec::new()),
            &mut ClosedPipe,
            ProtocolVersion::NEWEST,
        )
        .expect_err("a closed pipe fails the write");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        let tag = VersionExchangeError::of(&err).expect("tagged");
        assert_eq!(tag.step(), VersionExchangeStep::Write);
        assert_eq!(crate::error::rerr_for_io_error(&err), 12);
    }

    /// End of stream before the peer's version keeps its kind (the EOF whine)
    /// and is tagged as the read.
    #[test]
    fn version_read_eof_is_tagged_with_the_read_step() {
        let err = perform_handshake_with_max(
            &mut Cursor::new(Vec::new()),
            &mut Vec::new(),
            ProtocolVersion::NEWEST,
        )
        .expect_err("no peer version");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let tag = VersionExchangeError::of(&err).expect("tagged");
        assert_eq!(tag.step(), VersionExchangeStep::Read);
    }

    #[test]
    fn binary_handshake_negotiates_version() {
        // Client sends version 32
        let mut stdin = Cursor::new(vec![32, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result = perform_handshake(&mut stdin, &mut stdout).expect("handshake succeeds");
        assert_eq!(result.protocol.as_u8(), 32);

        // Server should respond with its own 4-byte version
        assert_eq!(stdout.len(), 4);
        assert_eq!(stdout[0], ProtocolVersion::NEWEST.as_u8());
    }

    // WHY: the first four bytes oc writes on an rsh connection, in either
    // role, are its protocol int (compat.c:612 write_int). Pinning the literal
    // bytes catches both a NEWEST change and an encoding change.
    #[test]
    fn golden_binary_advertisement_is_33_little_endian() {
        let mut stdin = Cursor::new(vec![33, 0, 0, 0]);
        let mut stdout = Vec::new();
        perform_handshake(&mut stdin, &mut stdout).expect("handshake succeeds");
        assert_eq!(stdout, [0x21, 0x00, 0x00, 0x00]);
    }
    #[test]
    fn max_version_caps_negotiated_below_remote() {
        // Remote advertises 32; we cap to 29 via --protocol=29. The negotiated
        // version must clamp to 29 and we must advertise 29 on the wire so the
        // peer's own MIN(remote, ours) converges to 29 too.
        // upstream: compat.c:612-615
        let mut stdin = Cursor::new(vec![32, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result = perform_handshake_with_max(&mut stdin, &mut stdout, ProtocolVersion::V29)
            .expect("handshake succeeds");
        assert_eq!(result.protocol, ProtocolVersion::V29);
        assert_eq!(stdout[0], 29, "must advertise the capped version");
    }

    #[test]
    fn max_version_does_not_raise_below_remote() {
        // We cap to 32 (default) but the remote only offers 30: negotiate 30.
        let mut stdin = Cursor::new(vec![30, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result = perform_handshake_with_max(&mut stdin, &mut stdout, ProtocolVersion::V32)
            .expect("handshake succeeds");
        assert_eq!(result.protocol, ProtocolVersion::V30);
        assert_eq!(stdout[0], 32);
    }

    #[test]
    fn max_version_30_and_31_are_honored() {
        for (cap, expected) in [(ProtocolVersion::V30, 30u8), (ProtocolVersion::V31, 31u8)] {
            let mut stdin = Cursor::new(vec![32, 0, 0, 0]);
            let mut stdout = Vec::new();
            let result = perform_handshake_with_max(&mut stdin, &mut stdout, cap)
                .expect("handshake succeeds");
            assert_eq!(result.protocol.as_u8(), expected);
            assert_eq!(stdout[0], expected);
        }
    }

    #[test]
    fn default_handshake_advertises_newest() {
        // The no-cap path is byte-identical to advertising NEWEST.
        let mut stdin = Cursor::new(vec![33, 0, 0, 0]);
        let mut stdout = Vec::new();
        let result = perform_handshake(&mut stdin, &mut stdout).expect("handshake succeeds");
        assert_eq!(result.protocol, ProtocolVersion::NEWEST);
        assert_eq!(stdout[0], ProtocolVersion::NEWEST.as_u8());
    }

    #[test]
    fn binary_handshake_caps_to_supported_version() {
        // Client sends a higher version than we support
        let mut stdin = Cursor::new(vec![99, 0, 0, 0]);
        let mut stdout = Vec::new();

        // Should fail because version 99 is not supported
        let result = perform_handshake(&mut stdin, &mut stdout);
        assert!(result.is_err());
    }

    // WHY: forward compatibility. upstream: compat.c:614-616 setup_protocol -
    // `if (protocol_version > remote_protocol) protocol_version =
    // remote_protocol;` never refuses a NEWER peer; ours stands. A peer
    // advertising 33 (rsync 3.5.1) or the hypothetical 40 (MAX_PROTOCOL_VERSION,
    // rsync.h:152) must negotiate down to our NEWEST, not abort.
    #[test]
    fn binary_handshake_clamps_newer_peer_to_newest() {
        for newer in [33u8, 34, 35, 40] {
            let mut stdin = Cursor::new(vec![newer, 0, 0, 0]);
            let mut stdout = Vec::new();

            let result = perform_handshake(&mut stdin, &mut stdout)
                .unwrap_or_else(|e| panic!("peer version {newer} must clamp, got error: {e}"));
            assert_eq!(result.protocol, ProtocolVersion::NEWEST);
            assert_eq!(stdout[0], ProtocolVersion::NEWEST.as_u8());
        }
    }

    // WHY: the clamp must not widen the sanity window. upstream: compat.c:627-631
    // setup_protocol refuses remote_protocol > MAX_PROTOCOL_VERSION (40) with the
    // shell-clean diagnostic and RERR_PROTOCOL (2).
    #[test]
    fn binary_handshake_refuses_version_beyond_upstream_max() {
        let mut stdin = Cursor::new(vec![41, 0, 0, 0]);
        let mut stdout = Vec::new();

        let error = perform_handshake(&mut stdin, &mut stdout)
            .expect_err("version 41 is beyond MAX_PROTOCOL_VERSION");
        assert_maps_to_rerr_protocol(&error);
    }

    // WHY: upstream reads the advertisement as one little-endian int
    // (io.c:read_int), so junk in the high bytes is a garbage exchange, not a
    // valid low-byte version. [33, 1, 0, 0] is 289, outside [MIN, MAX].
    #[test]
    fn binary_handshake_reads_little_endian_int_not_low_byte() {
        let mut stdin = Cursor::new(vec![33, 1, 0, 0]);
        let mut stdout = Vec::new();

        let error = perform_handshake(&mut stdin, &mut stdout)
            .expect_err("289 is outside the upstream sanity window");
        assert_maps_to_rerr_protocol(&error);
    }

    #[test]
    fn binary_handshake_rejects_version_zero() {
        let mut stdin = Cursor::new(vec![0, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result = perform_handshake(&mut stdin, &mut stdout);
        assert!(result.is_err());
    }

    // upstream: compat.c:609-610 + compat.c:161-164 - the non-local server runs
    // check_sub_protocol() before writing its version. A pre-release peer of the
    // SAME protocol whose subprotocol differs from ours forces the one-step
    // downgrade so both sides drop to the last mutually compatible protocol.
    // This is the WHY: without it, an oc server would advertise 32 to a
    // pre-release-32 peer and the two would disagree on wire semantics.
    #[test]
    fn server_handshake_downgrades_against_equal_prerelease_peer() {
        // Peer advertises numeric protocol 32 and, via its `-e` capability
        // string, subprotocol 7 of protocol 32 (a pre-release).
        let mut stdin = Cursor::new(vec![32, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result =
            perform_server_handshake(&mut stdin, &mut stdout, "-logDtpre32.7LsfxCIvu", NEWEST)
                .expect("handshake succeeds");

        assert_eq!(result.protocol, ProtocolVersion::V31);
        assert_eq!(
            stdout[0], 31,
            "server must advertise the downgraded version"
        );
    }

    // upstream: compat.c:155-159 - a pre-release of an OLDER protocol pins the
    // negotiated version to the last release of that older protocol.
    #[test]
    fn server_handshake_downgrades_against_older_prerelease_peer() {
        // Peer is a pre-release of protocol 30 (subprotocol 5).
        let mut stdin = Cursor::new(vec![30, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result =
            perform_server_handshake(&mut stdin, &mut stdout, "-logDtpre30.5LsfxCIvu", NEWEST)
                .expect("handshake succeeds");

        assert_eq!(result.protocol, ProtocolVersion::V29);
        assert_eq!(stdout[0], 29, "pins to their_protocol - 1");
    }

    // upstream: compat.c:144-153 - a stock release peer advertises `-e.<caps>`
    // whose leading '.' makes `atoi` return 0, so check_sub_protocol is a no-op.
    // This is the wire-transparency guarantee: current behaviour is unchanged for
    // every real release peer.
    #[test]
    fn server_handshake_noop_against_release_peer() {
        let mut stdin = Cursor::new(vec![33, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result =
            perform_server_handshake(&mut stdin, &mut stdout, "-logDtpre.LsfxCIvu", NEWEST)
                .expect("handshake succeeds");

        assert_eq!(result.protocol, ProtocolVersion::NEWEST);
        assert_eq!(stdout[0], ProtocolVersion::NEWEST.as_u8());
    }

    // A flag string with no `-e` capability payload carries no VER.SUB, so there
    // is nothing to reconcile and the newest version stands.
    #[test]
    fn server_handshake_noop_without_capability_string() {
        let mut stdin = Cursor::new(vec![33, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result = perform_server_handshake(&mut stdin, &mut stdout, "-logDtpr", NEWEST)
            .expect("handshake succeeds");

        assert_eq!(result.protocol, ProtocolVersion::NEWEST);
        assert_eq!(stdout[0], ProtocolVersion::NEWEST.as_u8());
    }

    // upstream: compat.c:609-610 - check_sub_protocol runs ONLY on the server
    // (am_server && !local_server). The client-side handshake has no client_info
    // channel, so a plain `perform_handshake` never reconciles: even when the
    // peer would be a pre-release, the client leaves the version untouched.
    #[test]
    fn client_handshake_never_reconciles() {
        let mut stdin = Cursor::new(vec![33, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result = perform_handshake(&mut stdin, &mut stdout).expect("handshake succeeds");

        assert_eq!(result.protocol, ProtocolVersion::NEWEST);
        assert_eq!(stdout[0], ProtocolVersion::NEWEST.as_u8());
    }

    // Pins the reconciliation mapping directly, independent of the I/O exchange.
    // upstream: compat.c:138-165 check_sub_protocol() driven from a release side.
    #[test]
    fn reconcile_subprotocol_matches_check_sub_protocol() {
        // Release peer / no VER.SUB -> unchanged.
        assert_eq!(reconcile_subprotocol(NEWEST, "-e.LsfxCIvu"), NEWEST);
        assert_eq!(reconcile_subprotocol(NEWEST, ""), NEWEST);
        // Equal-protocol pre-release peer -> newest - 1.
        assert_eq!(reconcile_subprotocol(NEWEST, "-e32.4LsfxCIvu"), 31);
        // Older-protocol pre-release peer -> their_protocol - 1.
        assert_eq!(reconcile_subprotocol(NEWEST, "-e31.2LsfxCIvu"), 30);
    }

    // upstream: options.c:912 + compat.c:612-615 - `--protocol=N` on the server
    // argv lowers the version the server ADVERTISES, not just the one it
    // settles on, so an upstream client logs `remote=N` and negotiates N.
    #[test]
    fn server_handshake_advertises_requested_protocol() {
        let mut stdin = Cursor::new(vec![33, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result = perform_server_handshake(&mut stdin, &mut stdout, "-logDtpre.LsfxCIvu", 29)
            .expect("handshake succeeds");

        assert_eq!(result.protocol, ProtocolVersion::V29);
        assert_eq!(stdout, 29i32.to_le_bytes());
    }

    // upstream: compat.c:614-615 - a requested version above the peer's is
    // clamped by the MIN with remote_protocol and is not an error; the raw
    // request still goes on the wire verbatim (write_int).
    #[test]
    fn server_handshake_writes_oversized_request_verbatim() {
        let mut stdin = Cursor::new(vec![32, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result = perform_server_handshake(&mut stdin, &mut stdout, "-logDtpre.LsfxCIvu", 40)
            .expect("handshake succeeds");

        assert_eq!(result.protocol, ProtocolVersion::V32);
        assert_eq!(stdout, 40i32.to_le_bytes());
    }

    // upstream: compat.c:637-640 - the floor is checked after the version was
    // written, so the peer sees the request before the refusal.
    #[test]
    fn server_handshake_refuses_request_below_minimum() {
        for requested in [19, 0, -5] {
            let mut stdin = Cursor::new(vec![33, 0, 0, 0]);
            let mut stdout = Vec::new();

            let error =
                perform_server_handshake(&mut stdin, &mut stdout, "-logDtpre.LsfxCIvu", requested)
                    .expect_err("below MIN_PROTOCOL_VERSION");

            assert_eq!(stdout, requested.to_le_bytes());
            assert_eq!(
                error.to_string(),
                "--protocol must be at least 20 on the Server."
            );
            assert!(
                error.get_ref().is_some_and(
                    <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                        protocol::ProtocolViolation,
                    >
                ),
                "{error:?}"
            );
        }
    }

    // A version upstream would speak (20..28) is deliberately unsupported here,
    // so it is refused with upstream's range-check wording at this build's
    // floor, naming the refused version, rather than mis-spoken.
    #[test]
    fn server_handshake_refuses_legacy_request_below_wire_floor() {
        let mut stdin = Cursor::new(vec![33, 0, 0, 0]);
        let mut stdout = Vec::new();

        let error = perform_server_handshake(&mut stdin, &mut stdout, "-logDtpre.LsfxCIvu", 25)
            .expect_err("below the wire floor");

        assert_eq!(stdout, 25i32.to_le_bytes());
        assert_eq!(
            error.to_string(),
            "--protocol must be at least 28 on the Server \
             (protocol version 25 is not supported by this build)."
        );
        assert!(
            error.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "{error:?}"
        );
    }

    // WHY: forward compatibility on the ASCII greeting path. upstream:
    // clientserver.c:269-282 exchange_protocols() leaves `protocol_version` at
    // ours when the peer is newer (SUBPROTOCOL_VERSION == 0 in releases), so a
    // 34.0 or 40.0 greeting negotiates to NEWEST and the response advertises it.
    #[test]
    fn legacy_handshake_clamps_newer_peer_to_newest() {
        for newer in ["@RSYNCD: 34.0\n", "@RSYNCD: 35.0\n", "@RSYNCD: 40.0\n"] {
            let mut stdin = Cursor::new(newer.as_bytes().to_vec());
            let mut stdout = Vec::new();

            let result = perform_legacy_handshake(&mut stdin, &mut stdout)
                .unwrap_or_else(|e| panic!("greeting {newer:?} must clamp, got error: {e}"));
            assert_eq!(result.protocol, ProtocolVersion::NEWEST);

            let response = String::from_utf8_lossy(&stdout);
            assert!(
                response.starts_with("@RSYNCD: 33"),
                "response must advertise the clamped version, got: {response}"
            );
        }
    }

    // WHY: the sanity window survives the clamp. upstream: compat.c:627-631 -
    // a peer beyond MAX_PROTOCOL_VERSION (40) is a garbage exchange and keeps
    // the shell-clean refusal with RERR_PROTOCOL (2).
    #[test]
    fn legacy_handshake_refuses_version_beyond_upstream_max() {
        let mut stdin = Cursor::new(b"@RSYNCD: 41.0\n".to_vec());
        let mut stdout = Vec::new();

        let error = perform_legacy_handshake(&mut stdin, &mut stdout)
            .expect_err("protocol 41 is beyond MAX_PROTOCOL_VERSION");
        assert_maps_to_rerr_protocol(&error);
    }

    #[test]
    fn legacy_handshake_parses_greeting() {
        let mut stdin = Cursor::new(b"@RSYNCD: 32.0\n".to_vec());
        let mut stdout = Vec::new();

        let result = perform_legacy_handshake(&mut stdin, &mut stdout).expect("handshake succeeds");
        assert_eq!(result.protocol.as_u8(), 32);

        let response = String::from_utf8_lossy(&stdout);
        assert!(response.starts_with("@RSYNCD: 32"));
    }

    /// Asserts that `error` is an `InvalidData` error tagged as a
    /// [`protocol::ProtocolViolation`], which the core exit-code mapper turns
    /// into `RERR_PROTOCOL` (exit 2) rather than `RERR_STREAMIO` (exit 12).
    fn assert_maps_to_rerr_protocol(error: &io::Error) {
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidData,
            "kind must stay InvalidData for backward compatibility"
        );
        assert!(
            error.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "out-of-range protocol version must map to RERR_PROTOCOL (2), not RERR_STREAMIO (12)"
        );
    }

    // WHY: upstream compat.c:627-632 exits RERR_PROTOCOL (2) for a peer protocol
    // version outside [MIN_PROTOCOL_VERSION, MAX_PROTOCOL_VERSION]. A drop-in
    // tool or wrapper script keys on that exit code to distinguish a protocol
    // mismatch (2) from a corrupt/truncated data stream (12), so the binary
    // handshake must tag the out-of-range version as a protocol violation.
    #[test]
    fn binary_handshake_out_of_range_version_maps_to_rerr_protocol() {
        let mut stdin = Cursor::new(vec![99, 0, 0, 0]);
        let mut stdout = Vec::new();

        let error = perform_handshake(&mut stdin, &mut stdout)
            .expect_err("version 99 is outside the supported range");
        assert_maps_to_rerr_protocol(&error);
    }

    // WHY: a zero version byte is an invalid protocol version, not a stream
    // error; upstream treats an out-of-range remote_protocol as RERR_PROTOCOL.
    #[test]
    fn binary_handshake_version_zero_maps_to_rerr_protocol() {
        let mut stdin = Cursor::new(vec![0, 0, 0, 0]);
        let mut stdout = Vec::new();

        let error = perform_handshake(&mut stdin, &mut stdout).expect_err("version 0 is invalid");
        assert_maps_to_rerr_protocol(&error);
    }

    // WHY: the legacy `@RSYNCD:` handshake path must classify an out-of-range
    // version identically to the binary path - protocol version 27 is below the
    // supported floor and must exit RERR_PROTOCOL (2), not RERR_STREAMIO (12).
    #[test]
    fn legacy_handshake_out_of_range_version_maps_to_rerr_protocol() {
        let mut stdin = Cursor::new(b"@RSYNCD: 27.0\n".to_vec());
        let mut stdout = Vec::new();

        let error = perform_legacy_handshake(&mut stdin, &mut stdout)
            .expect_err("protocol 27 is below the supported floor");
        assert_maps_to_rerr_protocol(&error);
    }

    // Regression guard: a legitimate in-range version must still negotiate
    // successfully and must NOT be misclassified as a protocol violation.
    #[test]
    fn binary_handshake_in_range_version_still_succeeds() {
        let mut stdin = Cursor::new(vec![30, 0, 0, 0]);
        let mut stdout = Vec::new();

        let result =
            perform_handshake(&mut stdin, &mut stdout).expect("in-range handshake succeeds");
        assert_eq!(result.protocol, ProtocolVersion::V30);
    }
}
