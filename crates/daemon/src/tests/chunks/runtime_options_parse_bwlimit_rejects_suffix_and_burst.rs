/// A bad number in a daemon option is refused with rsync's words: the option as
/// typed, popt's reason, and where to find help. The number is a bare integer,
/// so a size suffix, which the client's `--bwlimit` takes, is a bad one.
///
/// A negative limit is refused too, where rsync goes on without any limit.
///
/// upstream: options.c parse_arguments(), the `(in daemon mode)` line and its
/// `daemon_error:` hint; popt/popt.c poptBadOption() names the last word read.
#[test]
fn runtime_options_parse_bwlimit_rejects_suffix_and_burst() {
    const BAD: &str = "invalid numeric value";
    const RANGE: &str = "number too large or too small";
    for (args, named, reason) in [
        (vec!["--bwlimit=1m"], "--bwlimit=1m", BAD),
        (vec!["--bwlimit", "1m"], "1m", BAD),
        (vec!["--bwlimit=100:50"], "--bwlimit=100:50", BAD),
        (vec!["--bwlimit= 8M \n"], "--bwlimit= 8M \n", BAD),
        (vec!["--bwlimit=2147483648"], "--bwlimit=2147483648", RANGE),
        (vec!["--bwlimit=-1"], "--bwlimit=-1", RANGE),
        (vec!["--port=abc"], "--port=abc", BAD),
        (vec!["--port=70000"], "--port=70000", RANGE),
    ] {
        let args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
        let error = RuntimeOptions::parse(&args).expect_err("the number is refused");
        assert_eq!(error.exit_code(), 1, "{args:?}");
        let text = error.preamble().expect("the cause is printed first");
        let line = format!("rsync: {named}: {reason} (in daemon mode)\n(Type ");
        assert!(text.starts_with(&line), "{args:?}: {text}");
    }
}
