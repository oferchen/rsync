// The client's option words, folded the way the server's one popt pass reads
// them.
/// Folds the client's options into one letter word and joined long options.
///
/// rsync 3.5.2 sends its letters in one word, but a user adds more with `-M`,
/// and openrsync sends every letter as a word of its own. Each of them sets
/// what the long name sets, and the last one wins. The words from the `.`
/// marker on are operands and stay as they are.
///
/// The `refuse options` check must see the words as sent, so it runs first.
///
/// upstream: options.c:1757 - one `poptGetNextOpt()` loop reads every word.
///
/// # Errors
///
/// Returns the text of the refusal, without the `rsync: ` prefix.
fn fold_option_words(client_args: &[String]) -> Result<Vec<String>, String> {
    let (options, operands) = split_at_operands(client_args);
    // The rewrite takes an argv, whose first slot is the program name.
    let argv: Vec<OsString> = std::iter::once("rsyncd")
        .chain(options.iter().map(String::as_str))
        .map(OsString::from)
        .collect();
    let folded =
        core::server::server_argv::normalize_server_argv(&argv).map_err(|refusal| refusal.text)?;
    Ok(folded
        .into_iter()
        .skip(1)
        .map(|word| word.to_string_lossy().into_owned())
        .chain(operands.iter().cloned())
        .collect())
}

/// Splits the client's words at the `.` that ends its options.
fn split_at_operands(client_args: &[String]) -> (&[String], &[String]) {
    let end = client_args
        .iter()
        .position(|arg| arg == ".")
        .unwrap_or(client_args.len());
    client_args.split_at(end)
}

/// The place of the `.` in front of the operands, or the end of the words.
///
/// It is not always the first `.`: rsync 3.5.2 sends `--temp-dir . . m/d/` for
/// `-T .`, and the first one is a value there.
///
/// upstream: options.c:1757 - the `poptGetNextOpt()` loop takes the values, and
/// options.c:2629 takes what is left as the operands.
fn operand_marker(client_args: &[String]) -> usize {
    let mut place = 0;
    while let Some(word) = client_args.get(place).filter(|word| *word != ".") {
        let value_follows = match word.strip_prefix("--") {
            Some(name) => VALUE_OPTIONS.contains(&name),
            None => word.strip_prefix('-').is_some_and(bundle_takes_next_arg),
        };
        place += if value_follows { 2 } else { 1 };
    }
    place.min(client_args.len())
}

/// The word that holds the option letters, or an empty string.
///
/// `-B700` and `-@5` also begin with one dash. They hold a value, no letters,
/// and are read with the long options.
fn letter_word(folded: &[String]) -> &str {
    split_at_operands(folded)
        .0
        .iter()
        .find(|word| {
            word.starts_with('-')
                && !["--", "-B", "-@"]
                    .iter()
                    .any(|start| word.starts_with(start))
        })
        .map_or("", String::as_str)
}

/// The letters of a word, without the value of `-e`.
fn letters_of(word: &str) -> &str {
    word.split_once('e').map_or(word, |(letters, _)| letters)
}

/// The rate at which this side sends: the client's last `--bwlimit`, but never
/// more than the daemon's own.
///
/// `--bwlimit=0` and `--no-bwlimit` lift an earlier limit of the client.
///
/// upstream: options.c:856 and :2111-2123 - each option writes the one
/// variable. options.c:3023-3024 - the daemon's limit caps it.
fn bandwidth_limit_in_force(
    client_args: &[String],
    daemon_cap: Option<NonZeroU64>,
) -> Option<NonZeroU64> {
    let (options, _operands) = split_at_operands(client_args);
    let client_rate = options.iter().rev().find_map(|arg| {
        if arg == "--no-bwlimit" {
            return Some(None);
        }
        let value = arg.strip_prefix("--bwlimit=")?;
        Some(parse_bandwidth_limit(value).ok()?.rate())
    });
    match (client_rate.flatten(), daemon_cap) {
        (Some(client), Some(cap)) => Some(client.min(cap)),
        (client, cap) => client.or(cap),
    }
}

/// Whether the client asked for a dry run on this side only, as `-M-n` does.
///
/// No file can be sent then: the client waits for block checksums that a dry
/// run does not send, or sends some that a dry run does not read. A run that
/// sends no file ends normally.
///
/// The client puts its own `n` into the word that ends in its capabilities
/// (`e.LsfxCIvu`); the words from `-M` come behind it. Without that word the
/// two cannot be told apart, and the dry run is taken for the client's own.
///
/// upstream: options.c:3364 and :3458 in server_options(), :3751-3758 for `-M`.
fn dry_run_is_one_sided(client_args: &[String], folded: &[String]) -> bool {
    let own_word = split_at_operands(client_args).0.iter().find(|word| {
        !word.starts_with("--")
            && word
                .strip_prefix('-')
                .and_then(|letters| letters.split_once('e'))
                .is_some_and(|(_, value)| value.contains('.'))
    });
    own_word.is_some_and(|word| !letters_of(word).contains('n'))
        && letters_of(letter_word(folded)).contains('n')
}

#[cfg(test)]
mod option_words_tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    fn folded(line: &str) -> String {
        fold_option_words(&words(line)).expect(line).join(" ")
    }

    #[test]
    fn every_word_sets_the_same_letters() {
        for (sent, read) in [
            // The words of rsync 3.5.2, without and with `-M`.
            ("--server -tre.iLs . m/", "--server -tre.iLs . m/"),
            ("--server -tre.iLs -n . m/", "--server -trne.iLs . m/"),
            (
                "--server -tre.iLs --dry-run . m/",
                "--server -trne.iLs . m/",
            ),
            ("--server -tre.iLs --no-times . m/", "--server -re.iLs . m/"),
            ("--server -tre.iLs --no-t -t . m/", "--server -rte.iLs . m/"),
            // The words of openrsync.
            (
                "--server --sender -g -l -o -p -D -r -t --dirs . m/",
                "--server -glopDrtd --sender . m/",
            ),
            (
                "--server --delete-before -n -r -t --dirs . m/",
                "--server -nrtd --delete-before . m/",
            ),
            // What looks like an option behind the marker is a path.
            ("--server -r . m/ -n", "--server -r . m/ -n"),
        ] {
            assert_eq!(folded(sent), read, "sent: {sent}");
        }
    }

    #[test]
    fn a_value_is_never_read_as_letters() {
        for (sent, read, letters) in [
            ("--server -B700 . m/", "--server -B700 . m/", ""),
            ("--server -r -B700 . m/", "--server -r -B700 . m/", "-r"),
            ("--server -r -B 700 . m/", "--server -r -B700 . m/", "-r"),
            ("--server -@5 . m/", "--server -@5 . m/", ""),
            ("--server -r -@5 . m/", "--server -r -@5 . m/", "-r"),
            ("--server -T tnt . m/", "--server --temp-dir=tnt . m/", ""),
            (
                "--server -r -Ttnt . m/",
                "--server -r --temp-dir=tnt . m/",
                "-r",
            ),
            ("--server -e.nLs . m/", "--server -e.nLs . m/", "-e.nLs"),
            (
                "--server -r -e.nLs . m/",
                "--server -re.nLs . m/",
                "-re.nLs",
            ),
        ] {
            assert_eq!(folded(sent), read, "sent: {sent}");
            let folded = words(read);
            assert_eq!(letter_word(&folded), letters, "sent: {sent}");
            assert!(!letters_of(letters).contains('n'), "sent: {sent}");
        }
    }

    /// WHY: a first limit that stays in force slows the whole transfer down, and
    /// a path is no option.
    #[test]
    fn the_last_bandwidth_limit_is_in_force() {
        const KIB: u64 = 1024;
        for (sent, cap, rate) in [
            (
                "--server --bwlimit=2 -r --bwlimit=100 . m/",
                None,
                Some(100),
            ),
            ("--server --bwlimit=100 -r --bwlimit=2 . m/", None, Some(2)),
            ("--server --bwlimit=2 --bwlimit 100 . m/", None, Some(100)),
            ("--server --bwlimit=2 . m/ --bwlimit=100", None, Some(2)),
            ("--server -r . --bwlimit=100", None, None),
            ("--server --bwlimit=2 -r --bwlimit=0 . m/", None, None),
            ("--server --bwlimit=2 -r --no-bwlimit . m/", None, None),
            ("--server --no-bwlimit --bwlimit=2 . m/", None, Some(2)),
            // The daemon's own limit is the most a client gets.
            (
                "--server --bwlimit=2 --bwlimit=100 . m/",
                Some(50),
                Some(50),
            ),
            ("--server --bwlimit=100 --bwlimit=2 . m/", Some(50), Some(2)),
            ("--server --bwlimit=2 --bwlimit=0 . m/", Some(50), Some(50)),
        ] {
            let folded = fold_option_words(&words(sent)).expect(sent);
            let in_kib = |kib: u64| NonZeroU64::new(kib * KIB);
            assert_eq!(
                bandwidth_limit_in_force(&folded, cap.and_then(in_kib)),
                rate.and_then(in_kib),
                "sent: {sent}, daemon: {cap:?}"
            );
        }
    }

    #[test]
    fn a_word_that_popt_refuses_is_refused() {
        let refusal = fold_option_words(&words("--server -r -n! . m/"));
        assert_eq!(
            refusal,
            Err("on remote machine: -n!: unknown option".to_owned())
        );
    }

    #[test]
    fn a_dry_run_is_one_sided_only_when_the_client_is_known_not_to_do_it() {
        for (sent, one_sided) in [
            ("--server -tre.iLs -n . m/", true),
            ("--server -tre.iLs --dry-run . m/", true),
            ("--server -tre.iLs -vn . m/", true),
            ("--server -tre33.0iLs -n . m/", true),
            ("--server -ntre.iLs . m/", false),
            ("--server -ntre.iLs -n . m/", false),
            ("--server -tre.iLs . m/", false),
            // `n` in the value of `-e` is no option.
            ("--server -tre.nLs . m/", false),
            // openrsync, and rsync 3.5.2 at protocol 29.
            ("--server -n -r -t --dirs . m/", false),
            ("--server -ntr . m/", false),
            ("--server -tr -n . m/", false),
        ] {
            let sent_words = words(sent);
            let folded = fold_option_words(&sent_words).expect(sent);
            assert_eq!(
                dry_run_is_one_sided(&sent_words, &folded),
                one_sided,
                "sent: {sent}"
            );
        }
    }
}
