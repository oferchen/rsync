//! Protocol version argument parsing.

use std::ffi::OsStr;

use core::{
    client::PROTOCOL_INCOMPATIBLE_EXIT_CODE,
    message::{Message, Role},
    rsync_error,
};
use protocol::ProtocolVersion;

use crate::frontend::arguments::parse_popt_int;

/// upstream: compat.c:624-625 `setup_protocol()` - a peer version outside
/// `MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION` (rsync.h:148, :150).
const SHELL_CLEAN: &[&str] = &[
    "protocol version mismatch -- is your shell clean?",
    "(see the rsync manpage for an explanation)",
];
/// upstream: compat.c:633-634 `setup_protocol()` with `am_server` unset and
/// `MIN_PROTOCOL_VERSION` 20 (rsync.h:148).
const AT_LEAST: &[&str] = &["--protocol must be at least 20 on the Client."];
/// upstream: compat.c:638-639 `setup_protocol()` with `am_server` unset and
/// `PROTOCOL_VERSION` 33 (rsync.h:115).
const NO_MORE_THAN: &[&str] = &["--protocol must be no more than 33 on the Client."];

/// One `REFUSALS` row: the first and last `--protocol` value it covers, then
/// the lines a local copy and a remote transfer print for it.
type RefusalRow = (
    i32,
    i32,
    Option<&'static [&'static str]>,
    Option<&'static [&'static str]>,
);

/// What the client's `setup_protocol()` prints for a `--protocol` value before
/// it exits `RERR_PROTOCOL`. `None` is a value the transfer accepts.
///
/// upstream: compat.c:601-641. A local copy reads its own value back from the
/// forked server (`remote_protocol == protocol_version`), so compat.c:622-623
/// catches a value outside `20..=40` and compat.c:637 one in `34..=40`. Against
/// a remote peer `remote_protocol` is the peer's own in-range version and
/// compat.c:609-610 lowers a larger value to it, which leaves only
/// compat.c:632 for a value below 20.
///
/// A value above 40 sent to a remote peer is refused by that peer with the
/// `SHELL_CLEAN` lines (compat.c:622-626 on the server), so the same lines are
/// printed for it here, before any connection is made.
const REFUSALS: [RefusalRow; 3] = [
    (i32::MIN, 19, Some(SHELL_CLEAN), Some(AT_LEAST)),
    (34, 40, Some(NO_MORE_THAN), None),
    (41, i32::MAX, Some(SHELL_CLEAN), Some(SHELL_CLEAN)),
];

/// Classification of an accepted `--protocol` argument.
///
/// Upstream accepts protocol `20..=33` on the command line, but this build only
/// speaks `28..=33` over the wire. Values in `20..=27` are valid per upstream
/// and are meaningful only for a local copy, where no protocol is ever
/// negotiated (the local-copy executor never touches the wire).
#[derive(Debug)]
pub(crate) enum ProtocolArg {
    /// A wire-capable protocol version in `28..=33`.
    Supported(ProtocolVersion),
    /// An upstream-valid version in `20..=27`, below this build's wire floor.
    LegacyLocalOnly(u8),
    /// A version in `34..=40` on a remote transfer, which upstream lowers to
    /// the peer's version (compat.c:609-610): the transfer runs unpinned.
    PeerLimited,
}

/// Why a `--protocol` argument stops the run.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ProtocolArgError {
    /// popt cannot read the value as an `int`; holds `poptStrerror()`'s text
    /// (popt/popt.c:1651-1654). Exits `RERR_SYNTAX`.
    NotAnInt(&'static str),
    /// `setup_protocol()` refuses the value; holds the lines it prints ahead
    /// of the `RERR_PROTOCOL` trailer.
    Refused(&'static [&'static str]),
}

/// Parses and classifies the `--protocol` command-line argument.
///
/// upstream: options.c:863 binds `--protocol` with `POPT_ARG_INT`, so any `int`
/// passes the option parser and only `setup_protocol()` (compat.c:601-641)
/// range-checks it. What that check prints depends on whether the transfer is
/// `remote`; see `REFUSALS`.
pub(crate) fn parse_protocol_version_arg(
    value: &OsStr,
    remote: bool,
) -> Result<ProtocolArg, ProtocolArgError> {
    let requested = parse_popt_int(&value.to_string_lossy()).map_err(ProtocolArgError::NotAnInt)?;
    if let Some(&(_, _, local, peer)) = REFUSALS
        .iter()
        .find(|(first, last, _, _)| (*first..=*last).contains(&requested))
    {
        let lines = if remote { peer } else { local };
        return match lines {
            Some(lines) => Err(ProtocolArgError::Refused(lines)),
            None => Ok(ProtocolArg::PeerLimited),
        };
    }
    // `REFUSALS` covers every value outside `20..=33`.
    let Ok(raw) = u8::try_from(requested) else {
        return Err(ProtocolArgError::Refused(SHELL_CLEAN));
    };
    Ok(match ProtocolVersion::try_from(raw) {
        Ok(version) => ProtocolArg::Supported(version),
        Err(_) => ProtocolArg::LegacyLocalOnly(raw),
    })
}

/// Builds the exit-2 diagnostic for a legacy protocol requested over the wire.
///
/// upstream accepts 20..=27 and would negotiate it, but this build speaks only
/// 28..=33 over the wire, so a remote transfer at a legacy version is refused.
pub(crate) fn legacy_remote_rejection(raw: u8) -> Message {
    let supported = supported_protocols_list();
    rsync_error!(
        PROTOCOL_INCOMPATIBLE_EXIT_CODE,
        format!(
            "protocol version {raw} is not supported over the wire by this build (supported protocols are {supported}); it is accepted only for a local copy"
        )
    )
    .with_role(Role::Client)
}

const fn supported_protocols_list() -> &'static str {
    ProtocolVersion::supported_protocol_numbers_display()
}
