//! Tri-state flag resolution for paired `--foo` / `--no-foo` options.
//!
//! When both flags appear on the command line the one that occurs later wins,
//! matching upstream rsync's left-to-right option processing.

use std::ffi::OsString;

use crate::frontend::arguments::StopOption;

/// One option pair rsync 3.5.2 resolves by command-line position: the later
/// spelling wins, so neither may be refused as a conflict.
pub(crate) struct LastWinsPair {
    /// Clap id of the setting form.
    pub(crate) positive: &'static str,
    /// Clap id of the clearing (or opposite) form.
    pub(crate) negative: &'static str,
}

/// Every pair of separate clap args that rsync 3.5.2 treats as last-wins.
///
/// Each is resolved here and only here: `apply_last_wins_pairs` makes the two
/// args override each other, and the value readers below
/// (`tri_state_flag_*`, `leveled_flag_pair`, `device_class_flag`) read the
/// survivor.
pub(crate) const LAST_WINS_PAIRS: &[LastWinsPair] = &[
    // upstream: options.c:704-706 (`-H` counts, :1716-1717; `--no-H` resets to 0)
    LastWinsPair {
        positive: "hard-links",
        negative: "no-hard-links",
    },
    // upstream: options.c:682-683 (POPT_ARG_VAL on preserve_devices)
    LastWinsPair {
        positive: "devices",
        negative: "no-devices",
    },
    // upstream: options.c:685-686 (POPT_ARG_VAL on write_devices)
    LastWinsPair {
        positive: "write-devices",
        negative: "no-write-devices",
    },
    // upstream: options.c:687-688 (POPT_ARG_VAL on preserve_specials)
    LastWinsPair {
        positive: "specials",
        negative: "no-specials",
    },
    // upstream: options.c:727-729 (POPT_ARG_VAL on sparse_files)
    LastWinsPair {
        positive: "sparse",
        negative: "no-sparse",
    },
    // upstream: options.c:845-846, :885-886 (POPT_ARG_VAL on default_af_hint)
    LastWinsPair {
        positive: "ipv4",
        negative: "ipv6",
    },
    // upstream: options.c:843-844, :1831-1834 (OPT_NO_ICONV clears iconv_opt)
    LastWinsPair {
        positive: "iconv",
        negative: "no-iconv",
    },
];

/// Makes both args of every `LAST_WINS_PAIRS` entry override each other.
pub(crate) fn apply_last_wins_pairs(command: clap::Command) -> clap::Command {
    LAST_WINS_PAIRS.iter().fold(command, |command, pair| {
        command
            .mut_arg(pair.positive, |arg| arg.overrides_with(pair.negative))
            .mut_arg(pair.negative, |arg| arg.overrides_with(pair.positive))
    })
}

/// Collects every `--stop-after`/`--time-limit` and `--stop-at` value in argv order.
///
/// upstream: options.c:837-839, :2035-2058 - all three spellings assign
/// `stop_at_utime` after validating their own value, so the occurrences are
/// kept in order and resolved by `resolve_stop_options`.
pub(crate) fn stop_options_in_order(matches: &mut clap::ArgMatches) -> Vec<StopOption> {
    let mut indexed = indexed_values(matches, "stop-after", StopOption::After);
    indexed.extend(indexed_values(matches, "stop-at", StopOption::At));
    indexed.sort_unstable_by_key(|(index, _)| *index);
    indexed.into_iter().map(|(_, option)| option).collect()
}

/// Pairs each value of the argument `id` with its position on the command line.
fn indexed_values(
    matches: &mut clap::ArgMatches,
    id: &str,
    wrap: fn(OsString) -> StopOption,
) -> Vec<(usize, StopOption)> {
    let indices: Vec<usize> = matches
        .indices_of(id)
        .map(Iterator::collect)
        .unwrap_or_default();
    matches
        .remove_many::<OsString>(id)
        .map(|values| indices.into_iter().zip(values.map(wrap)).collect())
        .unwrap_or_default()
}

/// Resolves a tri-state flag pair where the positive flag takes precedence on tie.
///
/// Returns `Some(true)` if the positive flag is set (and appears last),
/// `Some(false)` if the negative flag is set (and appears last),
/// or `None` if neither is present.
pub(crate) fn tri_state_flag_positive_first(
    matches: &clap::ArgMatches,
    positive: &str,
    negative: &str,
) -> Option<bool> {
    tri_state_flag_with_order(matches, positive, negative, true)
}

/// Resolves `--super`, `--no-super` and `--fake-super` into
/// `(super_mode, fake_super)`.
///
/// Upstream parses all three into the single `am_root` variable, so the last
/// one given wins: `--no-super` after `--fake-super` turns fake-super off, and
/// `--fake-super` after `--super` drops the explicit `--super`.
///
/// upstream: options.c:671-673 - `POPT_ARG_VAL` into `am_root` (2, 0, -1).
pub(crate) fn am_root_flags(matches: &clap::ArgMatches) -> (Option<bool>, Option<bool>) {
    let index = |id: &str| matches.get_flag(id).then(|| matches.index_of(id)).flatten();
    let super_index = index("super").or_else(|| index("no-super"));
    match (index("fake-super"), super_index) {
        (Some(fake), Some(other)) if other > fake => (
            tri_state_flag_positive_first(matches, "super", "no-super"),
            None,
        ),
        (Some(_), _) => (None, Some(true)),
        (None, _) => (
            tri_state_flag_positive_first(matches, "super", "no-super"),
            None,
        ),
    }
}

/// Resolves a tri-state flag pair where the negative flag takes precedence on tie.
///
/// Returns `Some(true)` if the positive flag is set (and appears last),
/// `Some(false)` if the negative flag is set (and appears last),
/// or `None` if neither is present.
pub(crate) fn tri_state_flag_negative_first(
    matches: &clap::ArgMatches,
    positive: &str,
    negative: &str,
) -> Option<bool> {
    tri_state_flag_with_order(matches, positive, negative, false)
}

/// Resolves a tri-state flag pair using argument index ordering.
///
/// When both positive and negative flags are present, the one that appears
/// last on the command line wins. If indices are identical (e.g., bundled
/// short options), `prefer_positive_on_tie` breaks the tie.
fn tri_state_flag_with_order(
    matches: &clap::ArgMatches,
    positive: &str,
    negative: &str,
    prefer_positive_on_tie: bool,
) -> Option<bool> {
    tri_state_flag_indexed(matches, positive, negative, prefer_positive_on_tie)
        .map(|(value, _)| value)
}

/// Resolves a tri-state flag pair, returning both the winning value and the
/// command-line index that decided it.
///
/// Behaves exactly like [`tri_state_flag_with_order`] but exposes the deciding
/// index so callers can compose the result with another flag in argv order
/// (see [`archive_aware_flag`]).
fn tri_state_flag_indexed(
    matches: &clap::ArgMatches,
    positive: &str,
    negative: &str,
    prefer_positive_on_tie: bool,
) -> Option<(bool, usize)> {
    let positive_present = matches.get_flag(positive);
    let negative_present = matches.get_flag(negative);

    match (positive_present, negative_present) {
        (true, false) => Some((
            true,
            last_occurrence(matches, positive).unwrap_or(usize::MAX),
        )),
        (false, true) => Some((
            false,
            last_occurrence(matches, negative).unwrap_or(usize::MAX),
        )),
        (false, false) => None,
        (true, true) => {
            let positive_index = last_occurrence(matches, positive);
            let negative_index = last_occurrence(matches, negative);
            match (positive_index, negative_index) {
                (Some(pos), Some(neg)) => {
                    if pos > neg {
                        Some((true, pos))
                    } else if neg > pos {
                        Some((false, neg))
                    } else if prefer_positive_on_tie {
                        Some((true, pos))
                    } else {
                        Some((false, neg))
                    }
                }
                (Some(pos), None) => Some((true, pos)),
                (None, Some(neg)) => Some((false, neg)),
                (None, None) => Some((prefer_positive_on_tie, usize::MAX)),
            }
        }
    }
}

/// Resolves an archive-implied flag pair honoring `-a`'s command-line position.
///
/// upstream: options.c:1686 `case 'a'` expands `-a` in place during the argv
/// scan, assigning `preserve_* = 1` for every `-rlptgoD` dimension. Because that
/// scan is left-to-right and last-wins, a later individual `--no-X` overrides the
/// archive default and a later `-a` re-enables the dimension (`-a --no-perms`
/// clears perms; `--no-perms -a` keeps them). clap collapses repeated flags, so
/// the last index of `-a` (`archive_index`) is compared against the explicit
/// flag's deciding index: when `-a` comes afterwards the explicit setting is
/// discarded (returns `None`) so the archive default applies downstream via
/// `unwrap_or(archive)`; otherwise the explicit value stands.
pub(crate) fn archive_aware_flag(
    matches: &clap::ArgMatches,
    positive: &str,
    negative: &str,
    archive_index: Option<usize>,
    prefer_positive_on_tie: bool,
) -> Option<bool> {
    match tri_state_flag_indexed(matches, positive, negative, prefer_positive_on_tie) {
        Some((_, explicit_index)) if archive_index.is_some_and(|a| a > explicit_index) => None,
        Some((value, _)) => Some(value),
        None => None,
    }
}

/// Resolves `--devices`/`--no-devices` or `--specials`/`--no-specials` together
/// with `-D`/`--no-D` and `-a`, in command-line order.
///
/// upstream: options.c:682-683, :687-688 are POPT_ARG_VAL pairs, and
/// options.c:1700-1709 set both `preserve_devices` and `preserve_specials` for
/// `-a` and `-D` and clear both for `--no-D`, each at its own position. The
/// last of them wins, so `-D --no-devices` keeps specials only and
/// `--no-devices -D` keeps both. When `-a` comes last the explicit setting is
/// dropped (`None`) so the archive default applies downstream.
pub(crate) fn device_class_flag(
    matches: &clap::ArgMatches,
    positive: &str,
    negative: &str,
    archive_index: Option<usize>,
) -> Option<bool> {
    let own = tri_state_flag_indexed(matches, positive, negative, true);
    let grouped = tri_state_flag_indexed(matches, "archive-devices", "no-archive-devices", true);
    let latest = match (own, grouped) {
        (Some(own), Some(grouped)) => Some(if own.1 >= grouped.1 { own } else { grouped }),
        (own, grouped) => own.or(grouped),
    };
    match latest {
        Some((_, index)) if archive_index.is_some_and(|a| a > index) => None,
        Some((value, _)) => Some(value),
        None => None,
    }
}

/// Returns the highest argument index for a given flag id.
fn last_occurrence(matches: &clap::ArgMatches, id: &str) -> Option<usize> {
    matches.indices_of(id).and_then(Iterator::max)
}

/// Resolves a repeatable positive flag paired with a `--no-` negative into a
/// preservation level (0, 1, or 2).
///
/// The positive flag must use `ArgAction::Count` and mutually `overrides_with`
/// the negative so clap's left-to-right resolution already reflects the winner:
/// a later `--no-foo` clears the count, and a later `-ff` clears the negation.
/// This mirrors upstream rsync's popt processing where `--foo` does `level++`
/// and `--no-foo` resets `level = 0` (e.g. options.c:1698 `++preserve_atimes`,
/// options.c:1990 `preserve_xattrs++`). The level is capped at 2 because that is
/// the highest doubled letter upstream `server_options()` emits.
///
/// Returns `None` when neither flag is present, so callers can distinguish
/// "unset" from an explicit `--no-foo` (`Some(0)`).
pub(crate) fn leveled_flag_pair(
    matches: &clap::ArgMatches,
    positive: &str,
    negative: &str,
) -> Option<u8> {
    let count = matches.get_count(positive);
    let negated = matches.get_flag(negative);
    if count > 0 {
        Some(count.min(2))
    } else if negated {
        Some(0)
    } else {
        None
    }
}

#[cfg(test)]
mod last_wins_pairs_tests {
    use super::*;
    use crate::frontend::command_builder::clap_command;
    use clap::parser::ValueSource;

    fn token(command: &clap::Command, id: &str) -> String {
        let arg = command
            .get_arguments()
            .find(|arg| arg.get_id() == id)
            .unwrap_or_else(|| panic!("LAST_WINS_PAIRS names unknown arg {id}"));
        let long = arg.get_long().expect("pair args have a long name");
        if arg.get_action().takes_values() {
            format!("--{long}=UTF-8")
        } else {
            format!("--{long}")
        }
    }

    /// Each table row parses in both orders and the later spelling survives,
    /// as popt's left-to-right processing leaves it (see each row's citation).
    #[test]
    fn every_pair_resolves_to_the_later_option() {
        let command = apply_last_wins_pairs(clap_command("rsync"));
        for pair in LAST_WINS_PAIRS {
            let (first, second) = (
                token(&command, pair.positive),
                token(&command, pair.negative),
            );
            for (args, later, earlier) in [
                (
                    [first.as_str(), second.as_str()],
                    pair.negative,
                    pair.positive,
                ),
                (
                    [second.as_str(), first.as_str()],
                    pair.positive,
                    pair.negative,
                ),
            ] {
                let argv = ["rsync", args[0], args[1], "src/", "dst/"];
                let matches = command
                    .clone()
                    .try_get_matches_from(argv)
                    .unwrap_or_else(|e| panic!("{args:?}: {e}"));
                assert_eq!(
                    matches.value_source(later),
                    Some(ValueSource::CommandLine),
                    "{args:?} keeps {later}"
                );
                assert_ne!(
                    matches.value_source(earlier),
                    Some(ValueSource::CommandLine),
                    "{args:?} drops {earlier}"
                );
            }
        }
    }
}
