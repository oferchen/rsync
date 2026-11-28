#![deny(unsafe_code)]

//! Rewords `clap` parse failures as the line upstream's popt pass prints.
//!
//! upstream: options.c:2087-2090 formats `"%s%s: %s\n"` from `poptBadOption()`
//! (the argv token as typed, popt/popt.c:1616-1632) and `poptStrerror()`
//! (popt/popt.c:1634-1664), and option_error() (options.c:925-936) prints it
//! behind the program name.

use std::ffi::OsString;

use clap::Command as ClapCommand;
use clap::error::{ContextKind, ContextValue, ErrorKind};

use super::short_options::{classify_long_options, classify_short_options};

/// upstream: popt/popt.c:1638 `POPT_ERROR_NOARG`.
const MISSING_ARGUMENT: &str = "missing argument";

/// upstream: popt/popt.c:1640 `POPT_ERROR_UNWANTEDARG`.
const UNWANTED_ARGUMENT: &str = "option does not take an argument";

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
    match first_refusal(command, argv) {
        Some((token, text)) if text == expected => {
            clap::Error::raw(error.kind(), format!("{program}: {token}: {text}\n"))
        }
        _ => error,
    }
}

/// Walks `argv` the way popt does and returns the token and text of the first
/// refusal, if the walk can tell.
///
/// upstream: popt/popt.c:1367-1369 refuses a switch written `--name=value`;
/// popt.c:1392-1412 takes the next token as an option's value whatever it
/// looks like, and refuses the option only when no token is left.
/// popt.c:1290-1292 stops reading options at `--`.
///
/// The walk gives up on a token outside the option table, and on a value that
/// looks like an option: popt consumes that value, while `clap` reads it as
/// the next option, so the two no longer describe the same failure.
fn first_refusal<'a>(
    command: &ClapCommand,
    argv: &'a [OsString],
) -> Option<(&'a str, &'static str)> {
    let (flag_shorts, value_shorts) = classify_short_options(command);
    let longs = classify_long_options(command);

    let mut awaiting: Option<&str> = None;
    for token in argv.iter().skip(1) {
        let token = token.to_str()?;
        if awaiting.take().is_some() {
            if token.len() > 1 && token.starts_with('-') {
                return None;
            }
            continue;
        }
        if let Some(long) = token.strip_prefix("--") {
            if long.is_empty() {
                return None;
            }
            let (name, joined) = match long.split_once('=') {
                Some((name, _)) => (name, true),
                None => (long, false),
            };
            match (*longs.get(name)?, joined) {
                (false, true) => return Some((token, UNWANTED_ARGUMENT)),
                (true, false) => awaiting = Some(token),
                _ => {}
            }
        } else if let Some(cluster) = token.strip_prefix('-').filter(|rest| !rest.is_empty()) {
            for (offset, short) in cluster.char_indices() {
                if value_shorts.contains(&short) {
                    if offset + short.len_utf8() == cluster.len() {
                        awaiting = Some(token);
                    }
                    break;
                }
                if !flag_shorts.contains(&short) {
                    return None;
                }
            }
        }
    }
    awaiting.map(|token| (token, MISSING_ARGUMENT))
}
