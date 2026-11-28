//! Positional operand extraction and `--address` bind-address parsing.

use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

use core::{
    client::BindAddress,
    message::{
        Message, Role,
        strings::{ExitCodeMessage, exit_code_message},
    },
    rsync_error, tracked_message_source,
};

/// The `syntax or usage error` trailer (upstream: errcode.h RERR_SYNTAX).
pub(crate) const SYNTAX_ERROR: ExitCodeMessage = exit_template(1);

/// The `protocol incompatibility` trailer (upstream: errcode.h RERR_PROTOCOL).
pub(crate) const PROTOCOL_ERROR: ExitCodeMessage = exit_template(2);

/// The `error in rsync protocol data stream` trailer (upstream: errcode.h
/// RERR_STREAMIO).
pub(crate) const STREAM_IO_ERROR: ExitCodeMessage = exit_template(12);

/// The `requested action not supported` trailer (upstream: errcode.h
/// RERR_UNSUPPORTED).
pub(crate) const UNSUPPORTED_ERROR: ExitCodeMessage = exit_template(4);

/// Resolves an exit-code template at compile time, so a code missing from the
/// table fails the build instead of panicking at runtime.
const fn exit_template(code: i32) -> ExitCodeMessage {
    match exit_code_message(code) {
        Some(template) => template,
        None => panic!("exit code missing from the exit-code table"),
    }
}

/// Renders the `rsync error: <text> (code N) at <site> [<role>=...]` trailer
/// upstream's log_exit() (log.c) prints for `template`, citing the caller.
#[track_caller]
pub(crate) fn exit_trailer(template: ExitCodeMessage, role: Role) -> Message {
    template
        .to_message()
        .with_role(role)
        .with_source(tracked_message_source!())
}

/// An option token this build does not recognise, captured so the caller can
/// refuse it the way upstream's popt does.
#[derive(Debug)]
pub(crate) struct UnsupportedOption {
    option: OsString,
}

impl UnsupportedOption {
    /// Wraps the offending option token.
    pub(crate) const fn new(option: OsString) -> Self {
        Self { option }
    }

    /// Renders the refusal line naming the offending token.
    ///
    /// upstream: options.c:2087-2090 formats `"%s%s: %s\n"` from `poptBadOption()` and
    /// `poptStrerror()`, and option_error() (options.c:915) prints it behind
    /// the program name.
    pub(crate) fn refusal_line(&self, program: &str) -> String {
        format!(
            "{program}: {}: unknown option",
            self.option.to_string_lossy()
        )
    }

    /// Renders the refusal line a server prints for the offending token.
    ///
    /// upstream: options.c:2087-2088 prefixes popt's text with `on remote machine: `
    /// when `am_server`, which covers a local transfer's forked child too.
    pub(crate) fn remote_refusal_line(&self, program: &str) -> String {
        format!(
            "{program}: on remote machine: {}: unknown option",
            self.option.to_string_lossy()
        )
    }

    /// Returns the offending token.
    pub(crate) fn into_option(self) -> OsString {
        self.option
    }

    /// Renders the exit trailer that follows the refusal line.
    ///
    /// upstream: main.c:1917 `exit_cleanup(RERR_SYNTAX)` after option_error().
    #[track_caller]
    pub(crate) fn to_message(&self) -> Message {
        exit_trailer(SYNTAX_ERROR, Role::Client)
    }
}

fn is_option(argument: &OsStr) -> bool {
    let text = argument.to_string_lossy();
    let mut chars = text.chars();
    matches!(chars.next(), Some('-')) && chars.next().is_some()
}

/// Splits transfer operands from options, rejecting any unrecognised option.
///
/// Tokens after a `--` terminator are always treated as operands, even when
/// they start with `-`. A lone `-` is an operand (stdin/stdout), not an option.
pub(crate) fn extract_operands(
    arguments: Vec<OsString>,
) -> Result<Vec<OsString>, UnsupportedOption> {
    let mut operands = Vec::new();
    let mut accept_everything = false;

    for argument in arguments {
        if !accept_everything {
            if argument == "--" {
                accept_everything = true;
                continue;
            }

            if is_option(argument.as_os_str()) {
                return Err(UnsupportedOption::new(argument));
            }
        }

        operands.push(argument);
    }

    Ok(operands)
}

/// Parses the `--address` value into a `BindAddress`, resolving a hostname
/// when the value is not already a literal IP. The resolved socket keeps the
/// user's raw text and uses port 0 (the client picks the port later).
pub(crate) fn parse_bind_address_argument(value: &OsStr) -> Result<BindAddress, Message> {
    if value.is_empty() {
        return Err(rsync_error!(1, "--address requires a non-empty value").with_role(Role::Client));
    }

    let text = value.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(rsync_error!(1, "--address requires a non-empty value").with_role(Role::Client));
    }

    match resolve_bind_address(trimmed) {
        Ok(socket) => Ok(BindAddress::new(value.to_os_string(), socket)),
        Err(error) => {
            let formatted = format!("failed to resolve --address value '{trimmed}': {error}");
            Err(rsync_error!(1, formatted).with_role(Role::Client))
        }
    }
}

fn resolve_bind_address(text: &str) -> io::Result<SocketAddr> {
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, 0));
    }

    let candidate = if text.starts_with('[') {
        format!("{text}:0")
    } else if text.contains(':') {
        format!("[{text}]:0")
    } else {
        format!("{text}:0")
    };

    let mut resolved = candidate.to_socket_addrs()?;
    resolved
        .next()
        .map(|addr| SocketAddr::new(addr.ip(), 0))
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::AddrNotAvailable,
                "address resolution returned no results",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_option_single_dash_with_letter() {
        assert!(is_option(OsStr::new("-a")));
        assert!(is_option(OsStr::new("-v")));
        assert!(is_option(OsStr::new("-z")));
    }

    #[test]
    fn is_option_double_dash_long_option() {
        assert!(is_option(OsStr::new("--archive")));
        assert!(is_option(OsStr::new("--verbose")));
        assert!(is_option(OsStr::new("--delete")));
    }

    #[test]
    fn is_option_single_dash_alone() {
        // Single dash alone is NOT an option (it represents stdin/stdout)
        assert!(!is_option(OsStr::new("-")));
    }

    #[test]
    fn is_option_double_dash_alone() {
        // Double dash alone is NOT an option (it's the option terminator)
        assert!(is_option(OsStr::new("--")));
    }

    #[test]
    fn is_option_combined_short_options() {
        assert!(is_option(OsStr::new("-avz")));
        assert!(is_option(OsStr::new("-rltDz")));
    }

    #[test]
    fn is_option_regular_path() {
        assert!(!is_option(OsStr::new("file.txt")));
        assert!(!is_option(OsStr::new("path/to/file")));
        assert!(!is_option(OsStr::new("/absolute/path")));
    }

    #[test]
    fn is_option_empty_string() {
        assert!(!is_option(OsStr::new("")));
    }

    #[test]
    fn is_option_option_with_value() {
        assert!(is_option(OsStr::new("--port=8873")));
        assert!(is_option(OsStr::new("--config=/etc/rsyncd.conf")));
    }

    #[test]
    fn extract_operands_no_options() {
        let args = vec![OsString::from("source/"), OsString::from("dest/")];
        let result = extract_operands(args);
        assert!(result.is_ok());
        let operands = result.unwrap();
        assert_eq!(operands.len(), 2);
        assert_eq!(operands[0], "source/");
        assert_eq!(operands[1], "dest/");
    }

    #[test]
    fn extract_operands_with_unknown_option() {
        let args = vec![OsString::from("-x"), OsString::from("source/")];
        let result = extract_operands(args);
        assert!(result.is_err());
    }

    #[test]
    fn extract_operands_after_double_dash() {
        let args = vec![
            OsString::from("--"),
            OsString::from("-x"),
            OsString::from("source/"),
        ];
        let result = extract_operands(args);
        assert!(result.is_ok());
        let operands = result.unwrap();
        // -x is accepted as operand after --
        assert_eq!(operands.len(), 2);
        assert_eq!(operands[0], "-x");
        assert_eq!(operands[1], "source/");
    }

    #[test]
    fn extract_operands_double_dash_stripped() {
        let args = vec![OsString::from("--"), OsString::from("file")];
        let result = extract_operands(args);
        assert!(result.is_ok());
        let operands = result.unwrap();
        // The -- itself should not be in operands
        assert_eq!(operands.len(), 1);
        assert_eq!(operands[0], "file");
    }

    #[test]
    fn extract_operands_empty_input() {
        let args: Vec<OsString> = vec![];
        let result = extract_operands(args);
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn extract_operands_single_dash_allowed() {
        // Single dash (stdin/stdout) is not an option
        let args = vec![OsString::from("-"), OsString::from("dest/")];
        let result = extract_operands(args);
        assert!(result.is_ok());
        let operands = result.unwrap();
        assert_eq!(operands.len(), 2);
        assert_eq!(operands[0], "-");
    }

    #[test]
    fn extract_operands_long_option_rejected() {
        let args = vec![OsString::from("--unknown"), OsString::from("dest/")];
        let result = extract_operands(args);
        assert!(result.is_err());
    }

    #[test]
    fn extract_operands_option_with_value_rejected() {
        let args = vec![OsString::from("--port=8873"), OsString::from("dest/")];
        let result = extract_operands(args);
        assert!(result.is_err());
    }

    #[test]
    fn unsupported_option_renders_upstream_refusal() {
        let unsupported = UnsupportedOption::new(OsString::from("--unknown-opt"));
        assert_eq!(
            unsupported.refusal_line("rsync"),
            "rsync: --unknown-opt: unknown option"
        );
        let message = unsupported.to_message();
        assert_eq!(message.code(), Some(1));
        assert_eq!(message.text(), "syntax or usage error");
        assert_eq!(message.role(), Some(Role::Client));
        assert!(message.source().is_some(), "the trailer must cite its site");
        assert_eq!(
            unsupported.remote_refusal_line("rsync"),
            "rsync: on remote machine: --unknown-opt: unknown option"
        );
    }

    #[test]
    fn parse_bind_address_empty_value() {
        let result = parse_bind_address_argument(OsStr::new(""));
        assert!(result.is_err());
    }

    #[test]
    fn parse_bind_address_whitespace_only() {
        let result = parse_bind_address_argument(OsStr::new("   "));
        assert!(result.is_err());
    }

    #[test]
    fn parse_bind_address_ipv4() {
        let result = parse_bind_address_argument(OsStr::new("127.0.0.1"));
        assert!(result.is_ok());
        let addr = result.unwrap();
        assert_eq!(addr.raw().to_string_lossy(), "127.0.0.1");
    }

    #[test]
    fn parse_bind_address_ipv6() {
        let result = parse_bind_address_argument(OsStr::new("::1"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_bind_address_ipv4_any() {
        let result = parse_bind_address_argument(OsStr::new("0.0.0.0"));
        assert!(result.is_ok());
    }
}
