use super::common::*;
use super::*;

/// upstream: options.c:2087-2090 formats popt's refusal and option_error()
/// (options.c:933) prints it as one `rsync: ...` line; main.c:1917 then exits
/// with RERR_SYNTAX and log_exit()'s trailer.
#[test]
fn option_error_is_reported_in_rsyncs_one_line_form() {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let status = run(
        [OsString::from(RSYNC), OsString::from("--version=extra")],
        &mut stdout,
        &mut stderr,
    );

    assert_eq!(status, 1);
    assert!(stdout.is_empty());

    let rendered = String::from_utf8(stderr).expect("diagnostic is valid UTF-8");
    let lines: Vec<&str> = rendered.lines().collect();
    assert_eq!(lines.len(), 2, "{rendered}");
    assert_eq!(
        lines[0],
        "rsync: --version=extra: option does not take an argument"
    );
    assert!(
        lines[1].starts_with("rsync error: syntax or usage error (code 1) at "),
        "{rendered}"
    );
}
