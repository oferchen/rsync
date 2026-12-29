use super::common::*;
use super::*;

/// upstream: options.c:2658-2667 - the partial directory turns `keep_partial`
/// back on after the whole command line is read, so `--no-partial` does not
/// clear it.
#[test]
fn parse_args_keeps_partial_dir_under_no_partial() {
    let parsed = parse_args([
        OsString::from(RSYNC),
        OsString::from("--partial-dir=.rsync-partial"),
        OsString::from("--no-partial"),
        OsString::from("source"),
        OsString::from("dest"),
    ])
    .expect("parse");

    assert!(parsed.partial);
    assert_eq!(
        parsed.partial_dir.as_deref(),
        Some(std::path::Path::new(".rsync-partial"))
    );
}
