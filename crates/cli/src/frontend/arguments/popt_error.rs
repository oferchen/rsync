#![deny(unsafe_code)]

//! Rewords `clap` parse failures as the line upstream's popt pass prints.
//!
//! upstream: options.c:2087-2090 formats `"%s%s: %s\n"` from `poptBadOption()`
//! (the argv token as typed, popt/popt.c:1616-1632) and `poptStrerror()`
//! (popt/popt.c:1634-1664), and option_error() (options.c:925-936) prints it
//! behind the program name.

use std::collections::HashMap;
use std::ffi::OsString;

use clap::Command as ClapCommand;
use clap::error::{ContextKind, ContextValue, ErrorKind};

use core::server::server_argv::{
    PlatformOption, unsupported_long_option, unsupported_short_option,
};

use super::short_options::{classify_long_options, classify_short_options};

/// upstream: popt/popt.c:1638 `POPT_ERROR_NOARG`.
const MISSING_ARGUMENT: &str = "missing argument";

/// upstream: popt/popt.c:1640 `POPT_ERROR_UNWANTEDARG`.
const UNWANTED_ARGUMENT: &str = "option does not take an argument";

/// upstream: popt/popt.c:1652 `POPT_ERROR_BADNUMBER`.
const BAD_NUMBER: &str = "invalid numeric value";

/// upstream: popt/popt.c:1654 `POPT_ERROR_OVERFLOW`.
const OVERFLOW: &str = "number too large or too small";

/// The popt argument types that read a number.
#[derive(Clone, Copy)]
enum PoptNumber {
    /// upstream: popt/popt.c:1149-1152 `POPT_ARG_INT`.
    Int,
    /// A `POPT_ARG_INT` that must also be a TCP port: see [`parse_popt_port`].
    Port,
}

impl PoptNumber {
    /// Reads `value` as popt reads this argument type.
    fn read(self, value: &str) -> Result<i64, &'static str> {
        match self {
            Self::Int => parse_popt_int(value).map(i64::from),
            Self::Port => parse_popt_port(value).map(i64::from),
        }
    }
}

/// The client options popt converts to a number itself, by `clap` id, with
/// the popt argument type of each.
///
/// upstream: options.c:670 `modify-window` (and `-@`), :751 `max-delete`,
/// :782-783 `compress-level`/`zl`, :784-785 `compress-threads`/`zt`, :832
/// `timeout`, :834 `contimeout`, :855 `port`, :863 `protocol`, :864
/// `checksum-seed` - every `long_options[]` entry of a numeric popt type. The
/// size and time options (`--max-size`, `--bwlimit`, `--stop-after`, ...) are
/// `POPT_ARG_STRING` there: rsync parses those itself and words its own
/// refusals.
const POPT_NUMBER_OPTIONS: &[(&str, PoptNumber)] = &[
    ("modify-window", PoptNumber::Int),
    ("max-delete", PoptNumber::Int),
    ("compress-level", PoptNumber::Int),
    ("compress-threads", PoptNumber::Int),
    ("timeout", PoptNumber::Int),
    ("contimeout", PoptNumber::Int),
    ("port", PoptNumber::Port),
    ("protocol", PoptNumber::Int),
    ("checksum-seed", PoptNumber::Int),
];

/// Reads a value the way popt reads a `POPT_ARG_INT`.
///
/// upstream: popt/popt.c:1081-1096 `poptParseInteger()` reads the value with
/// `strtoll(val, &end, 0)` - optional leading whitespace and sign, then a hex
/// (`0x`), octal (leading `0`) or decimal number - and rejects any unparsed
/// tail; popt.c:1149-1152 then refuses a value outside `int`. The error strings
/// are popt.c:1651-1654 `poptStrerror()`. An empty value converts nothing and
/// leaves `end` at a NUL, so popt accepts it as 0.
pub(crate) fn parse_popt_int(value: &str) -> Result<i32, &'static str> {
    if value.is_empty() {
        return Ok(0);
    }
    let unsigned = value.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, unsigned) = match unsigned.as_bytes().first() {
        Some(b'-') => (true, &unsigned[1..]),
        Some(b'+') => (false, &unsigned[1..]),
        _ => (false, unsigned),
    };
    let (radix, digits) = match unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        Some(hex) if hex.starts_with(|c: char| c.is_ascii_hexdigit()) => (16, hex),
        _ if unsigned.len() > 1 && unsigned.starts_with('0') => (8, &unsigned[1..]),
        _ => (10, unsigned),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err(BAD_NUMBER);
    }
    // A magnitude beyond i64 saturates in strtoll and is then out of int range.
    let magnitude = i64::from_str_radix(digits, radix).map_err(|_| OVERFLOW)?;
    let signed = if negative { -magnitude } else { magnitude };
    i32::try_from(signed).map_err(|_| OVERFLOW)
}

/// Reads a `--port` value: a number popt accepts that is also a TCP port.
///
/// A deliberate difference from rsync 3.5.2, which checks no range: it turns
/// a negative port into the default (main.c:1613-1614) and hands any other
/// value to getaddrinfo() in decimal (socket.c:395), where glibc keeps the low
/// 16 bits and `--port=70000` dials 4464. A value outside 0-65535 is refused
/// here instead, with popt's overflow text, as upstream has no line for it.
pub(crate) fn parse_popt_port(value: &str) -> Result<u16, &'static str> {
    u16::try_from(parse_popt_int(value)?).map_err(|_| OVERFLOW)
}

/// Refuses an option this platform cannot honour and a number popt would
/// refuse, whichever comes first, and otherwise returns `argv` with every
/// number popt converts rewritten as popt read it.
///
/// A refusal is popt's line naming the token as typed
/// (`--port=abc: invalid numeric value`, or the value token alone when it was
/// written apart from its option). An accepted value is rewritten in decimal
/// and joined to its option (`--timeout 0x10` becomes `--timeout=16`), so the
/// parsers behind `clap` see the number popt stored whatever its spelling.
pub(crate) fn popt_numbers(
    command: &ClapCommand,
    argv: &[OsString],
    program: &str,
) -> Result<Vec<OsString>, clap::Error> {
    let walk = popt_walk(command, argv);
    if let Some(option) = walk.unsupported {
        return Err(unsupported_option_error(program, option));
    }
    match walk.refusal {
        Some((token, text)) if text == BAD_NUMBER || text == OVERFLOW => Err(option_error(
            program,
            ErrorKind::ValueValidation,
            format_args!("{token}: {text}"),
        )),
        _ => Ok(walk.argv),
    }
}

/// Builds the failure upstream's option_error() prints for an `err_buf`
/// cause: the program name, then the cause on its own line.
///
/// Every refusal `parse_arguments()` writes into `err_buf` reaches the user
/// through this one line, so a cause built here never needs its own prefix.
///
/// upstream: options.c:933 option_error() - `RSYNC_NAME ": %s"`,
/// called from main.c:1916 before exit_cleanup(RERR_SYNTAX)
pub(crate) fn option_error(
    program: &str,
    kind: ErrorKind,
    cause: impl std::fmt::Display,
) -> clap::Error {
    clap::Error::raw(kind, format!("{program}: {cause}\n"))
}

/// The client's refusal of an option this platform cannot honour.
///
/// upstream: options.c:1433-1448 `create_refuse_error()`.
pub(crate) fn unsupported_option_error(program: &str, option: &PlatformOption) -> clap::Error {
    option_error(
        program,
        ErrorKind::ValueValidation,
        format_args!("This rsync does not support {option}"),
    )
}

/// The first option in `argv` that this platform cannot honour, unless popt
/// stops at something else before it.
pub(crate) fn first_unsupported_option(
    command: &ClapCommand,
    argv: &[OsString],
) -> Option<&'static PlatformOption> {
    popt_walk(command, argv).unsupported
}

/// Replaces a `clap` failure with popt's line for the same `argv`, when popt
/// ends in the refusal `clap` reported.
///
/// Two refusals carry over: a value joined to a switch
/// (`UNWANTED_ARGUMENT`) and a value-taking option that ends the command
/// line (`MISSING_ARGUMENT`). Any other failure is returned unchanged,
/// because `clap` does not say what popt would have printed for it.
pub(crate) fn popt_error(
    error: clap::Error,
    command: &ClapCommand,
    argv: &[OsString],
    program: &str,
) -> clap::Error {
    let expected = match error.kind() {
        ErrorKind::TooManyValues => UNWANTED_ARGUMENT,
        ErrorKind::InvalidValue
            if error.get(ContextKind::InvalidValue)
                == Some(&ContextValue::String(String::new())) =>
        {
            MISSING_ARGUMENT
        }
        _ => return error,
    };
    match popt_walk(command, argv).refusal {
        Some((token, text)) if text == expected => {
            option_error(program, error.kind(), format_args!("{token}: {text}"))
        }
        _ => error,
    }
}

/// What a walk over `argv` in popt's order found.
struct PoptWalk<'a> {
    /// `argv` with each number the walk read rewritten in decimal and joined
    /// to its option. Tokens the walk did not read are carried over as typed.
    argv: Vec<OsString>,
    /// The token and text of the first refusal, if the walk can tell.
    refusal: Option<(&'a str, &'static str)>,
    /// The option the walk stopped at because this platform cannot honour it.
    unsupported: Option<&'static PlatformOption>,
}

/// A number option whose value is the next token.
struct PendingNumber {
    /// The switches clustered ahead of a short number option (`-v` of `-v@`).
    switches: Option<String>,
    /// The long spelling the value is joined to.
    option: String,
    kind: PoptNumber,
}

/// Maps the long spellings of [`POPT_NUMBER_OPTIONS`] to their argument type,
/// and their short letters to a long spelling and that type.
fn classify_number_options(
    command: &ClapCommand,
) -> (
    HashMap<String, PoptNumber>,
    HashMap<char, (String, PoptNumber)>,
) {
    let mut longs = HashMap::new();
    let mut shorts = HashMap::new();
    for argument in command.get_arguments() {
        let Some(&(_, kind)) = POPT_NUMBER_OPTIONS
            .iter()
            .find(|(id, _)| argument.get_id().as_str() == *id)
        else {
            continue;
        };
        for long in argument.get_long_and_visible_aliases().unwrap_or_default() {
            longs.insert(long.to_owned(), kind);
        }
        if let (Some(short), Some(long)) = (argument.get_short(), argument.get_long()) {
            shorts.insert(short, (format!("--{long}"), kind));
        }
    }
    (longs, shorts)
}

/// Walks `argv` the way popt does, up to the first refusal.
///
/// upstream: popt/popt.c:1367-1369 refuses a switch written `--name=value`;
/// popt.c:1380-1412 takes the rest of a short cluster (less one leading `=`)
/// or else the next token as an option's value whatever it looks like, and
/// refuses the option only when no token is left; popt.c:1132-1157 converts a
/// number as soon as it is read. popt.c:1290-1292 stops reading options at
/// `--`, and options.c:2003-2005 ends rsync's option loop at `--help`.
///
/// The walk gives up on a token outside the option table, and on a value that
/// looks like an option unless its option reads a number: popt consumes that
/// value, while `clap` reads it as the next option, so the two no longer
/// describe the same failure.
fn popt_walk<'a>(command: &ClapCommand, argv: &'a [OsString]) -> PoptWalk<'a> {
    let (flag_shorts, value_shorts) = classify_short_options(command);
    let longs = classify_long_options(command);
    let (number_longs, number_shorts) = classify_number_options(command);

    let mut rewritten: Vec<OsString> = argv.iter().take(1).cloned().collect();
    // `rewritten` stands for `argv[..kept]`.
    let mut kept = rewritten.len();
    let mut awaiting: Option<(&'a str, Option<PendingNumber>)> = None;
    let mut tokens = argv.iter().enumerate().skip(1);
    let mut unsupported = None;

    let refusal = 'walk: loop {
        let Some((index, token)) = tokens.next() else {
            break awaiting.take().map(|(token, _)| (token, MISSING_ARGUMENT));
        };
        let Some(token) = token.to_str() else {
            break None;
        };
        if let Some((_, pending)) = awaiting.take() {
            match pending {
                Some(number) => match number.kind.read(token) {
                    Ok(value) => {
                        rewritten.extend(number.switches.map(OsString::from));
                        rewritten.push(format!("{}={value}", number.option).into());
                    }
                    Err(text) => break Some((token, text)),
                },
                None if token.len() > 1 && token.starts_with('-') => break None,
                None => rewritten.push(token.into()),
            }
            kept = index + 1;
            continue;
        }
        if let Some(long) = token.strip_prefix("--") {
            let (name, joined) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            if name == "help" {
                break None;
            }
            let Some(&takes_value) = longs.get(name) else {
                break None;
            };
            if joined.is_none()
                && let Some(option) = unsupported_long_option(name)
            {
                unsupported = Some(option);
                break None;
            }
            let number = number_longs.get(name).copied();
            match (takes_value, joined, number) {
                (false, Some(_), _) => break Some((token, UNWANTED_ARGUMENT)),
                (true, Some(value), Some(kind)) => match kind.read(value) {
                    Ok(value) => rewritten.push(format!("--{name}={value}").into()),
                    Err(text) => break Some((token, text)),
                },
                (true, None, Some(kind)) => {
                    let pending = PendingNumber {
                        switches: None,
                        option: format!("--{name}"),
                        kind,
                    };
                    awaiting = Some((token, Some(pending)));
                    continue;
                }
                (true, None, None) => {
                    awaiting = Some((token, None));
                    rewritten.push(token.into());
                }
                _ => rewritten.push(token.into()),
            }
        } else if let Some(cluster) = token.strip_prefix('-').filter(|rest| !rest.is_empty()) {
            let mut number = None;
            for (offset, short) in cluster.char_indices() {
                if value_shorts.contains(&short) {
                    let value = &cluster[offset + short.len_utf8()..];
                    match number_shorts.get(&short) {
                        Some((option, kind)) => number = Some((offset, value, option, *kind)),
                        None if value.is_empty() => awaiting = Some((token, None)),
                        None => {}
                    }
                    break;
                }
                if !flag_shorts.contains(&short) {
                    break 'walk None;
                }
                if let Some(option) = unsupported_short_option(short) {
                    unsupported = Some(option);
                    break 'walk None;
                }
            }
            match number {
                Some((offset, value, option, kind)) => {
                    let switches = (offset > 0).then(|| format!("-{}", &cluster[..offset]));
                    if value.is_empty() {
                        let pending = PendingNumber {
                            switches,
                            option: option.clone(),
                            kind,
                        };
                        awaiting = Some((token, Some(pending)));
                        continue;
                    }
                    match kind.read(value.strip_prefix('=').unwrap_or(value)) {
                        Ok(value) => {
                            rewritten.extend(switches.map(OsString::from));
                            rewritten.push(format!("{option}={value}").into());
                        }
                        Err(text) => break Some((token, text)),
                    }
                }
                None => rewritten.push(token.into()),
            }
        } else {
            rewritten.push(token.into());
        }
        kept = index + 1;
    };

    rewritten.extend_from_slice(&argv[kept..]);
    PoptWalk {
        argv: rewritten,
        refusal,
        unsupported,
    }
}
