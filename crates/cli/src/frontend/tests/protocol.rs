use super::common::*;
use super::*;

#[test]
fn protocol_option_accepted_on_local_copy() {
    // upstream: setup_protocol (compat.c:632-641) runs for local copies too, so
    // `--protocol=N` (20..=33) is accepted on a local transfer (exit 0) and the
    // copy proceeds. This build ignores the value for a local copy.
    let temp = test_support::create_tempdir();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    std::fs::write(&source, b"data").expect("write source");
    let (code, _stdout, _stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--protocol=30"),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);
    assert_eq!(code, 0);
    assert!(destination.exists());
}

/// upstream: popt/popt.c:1081-1096 reads a `POPT_ARG_INT` with
/// `strtoll(val, &end, 0)`, and compat.c:601-641 accepts `20..=33` on a local
/// copy. Every spelling below exits 0 on rsync 3.5.2, measured.
#[test]
fn protocol_values_rsync_accepts_are_classified() {
    for (text, remote, expected) in [
        ("28", false, 28),
        ("33", true, 33),
        (" 30", true, 30),
        ("+31", true, 31),
        ("0x1e", true, 30),
    ] {
        match parse_protocol_version_arg(OsStr::new(text), remote) {
            Ok(ProtocolArg::Supported(version)) => assert_eq!(version.as_u8(), expected, "{text}"),
            other => panic!("{text:?} is wire-supported, got {other:?}"),
        }
    }
    for (text, expected) in [("20", 20), ("27", 27)] {
        match parse_protocol_version_arg(OsStr::new(text), false) {
            Ok(ProtocolArg::LegacyLocalOnly(raw)) => assert_eq!(raw, expected),
            other => panic!("{text:?} is below the wire floor, got {other:?}"),
        }
    }
}

/// upstream: compat.c:609-610 lowers a `--protocol` above the peer's version
/// to it, so a push or pull with `--protocol=34` or `--protocol=40` runs and
/// exits 0 on rsync 3.5.2 (measured over a remote shell and against a daemon).
/// Refusing it, as a local copy must, would fail a transfer rsync completes.
#[test]
fn protocol_above_newest_is_left_to_the_peer_on_a_remote_transfer() {
    for text in ["34", "40"] {
        assert!(
            matches!(
                parse_protocol_version_arg(OsStr::new(text), true),
                Ok(ProtocolArg::PeerLimited)
            ),
            "{text}"
        );
    }
}

const LOCAL: [&str; 2] = ["source", "dest"];
const PUSH: [&str; 2] = ["source", "host:dest"];
const PULL: [&str; 2] = ["host:source", "dest"];

const SHELL_CLEAN: [&str; 2] = [
    "protocol version mismatch -- is your shell clean?",
    "(see the rsync manpage for an explanation)",
];
const AT_LEAST: [&str; 1] = ["--protocol must be at least 20 on the Client."];
const NO_MORE_THAN: [&str; 1] = ["--protocol must be no more than 33 on the Client."];

/// A `--protocol` value `setup_protocol()` refuses prints the client's lines
/// and the `protocol incompatibility` trailer under the client's role, exit 2.
///
/// upstream: compat.c:622-640. Every row is the client's own output on rsync
/// 3.5.2, measured: the local rows from a local copy (whose forked server
/// prints the same refusal a second time under `[Receiver=...]`), the push and
/// pull rows over a remote shell and against a daemon. A script that greps
/// stderr for these lines to tell a bad `--protocol` from another protocol
/// failure must match oc too.
#[test]
fn a_refused_protocol_prints_rsyncs_lines_and_role() {
    let rows: [(&str, [&str; 2], &[&str], &str); 12] = [
        ("19", LOCAL, &SHELL_CLEAN, "sender"),
        ("0", LOCAL, &SHELL_CLEAN, "sender"),
        ("", LOCAL, &SHELL_CLEAN, "sender"),
        ("-1", LOCAL, &SHELL_CLEAN, "sender"),
        ("41", LOCAL, &SHELL_CLEAN, "sender"),
        ("34", LOCAL, &NO_MORE_THAN, "sender"),
        ("40", LOCAL, &NO_MORE_THAN, "sender"),
        ("19", PUSH, &AT_LEAST, "sender"),
        ("0", PUSH, &AT_LEAST, "sender"),
        ("19", PULL, &AT_LEAST, "Receiver"),
        ("0", PULL, &AT_LEAST, "Receiver"),
        ("-1", PULL, &AT_LEAST, "Receiver"),
    ];
    for (value, operands, expected, role) in rows {
        let (code, stdout, stderr) = run_with_args([
            OsString::from(RSYNC),
            OsString::from(format!("--protocol={value}")),
            OsString::from(operands[0]),
            OsString::from(operands[1]),
        ]);
        let text = String::from_utf8(stderr).expect("diagnostic is UTF-8");
        let lines: Vec<&str> = text.lines().collect();
        let context = format!("--protocol={value} {operands:?}: {text}");
        assert_eq!(code, 2, "{context}");
        assert!(stdout.is_empty(), "{context}");
        let (trailer, cause) = lines.split_last().expect("a trailer line");
        assert_eq!(cause, expected, "{context}");
        assert!(
            trailer.starts_with("rsync error: protocol incompatibility (code 2) at "),
            "{context}"
        );
        assert!(
            trailer.ends_with(&format!("[{role}={}]", branding::rust_version())),
            "{context}"
        );
    }
}

/// A `--protocol` value popt cannot read as an `int` is an option error: the
/// cause line names the option as typed and the trailer is the client's
/// `syntax or usage error`, exit 1.
///
/// upstream: options.c:2087-2090 and main.c:1916-1917, with popt's text from
/// popt/popt.c:1651-1654. Each line is rsync 3.5.2's, measured.
#[test]
fn a_protocol_popt_cannot_read_is_an_option_error() {
    let rows = [
        ("abc", "rsync: --protocol=abc: invalid numeric value"),
        ("30x", "rsync: --protocol=30x: invalid numeric value"),
        ("1e1", "rsync: --protocol=1e1: invalid numeric value"),
        (
            "2147483648",
            "rsync: --protocol=2147483648: number too large or too small",
        ),
        (
            "-2147483649",
            "rsync: --protocol=-2147483649: number too large or too small",
        ),
    ];
    for (value, expected) in rows {
        let (code, stdout, stderr) = run_with_args([
            OsString::from(RSYNC),
            OsString::from(format!("--protocol={value}")),
            OsString::from("source"),
            OsString::from("dest"),
        ]);
        let text = String::from_utf8(stderr).expect("diagnostic is UTF-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(code, 1, "{text}");
        assert!(stdout.is_empty(), "{text}");
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(lines[0], expected);
        assert!(
            lines[1].starts_with("rsync error: syntax or usage error (code 1) at "),
            "{text}"
        );
        assert_contains_client_trailer(lines[1]);
    }
}

#[test]
fn parse_args_accepts_boundary_protocol_versions() {
    for version in ["28", "30", "32"] {
        let result = parse_args([
            OsString::from(RSYNC),
            OsString::from(format!("--protocol={version}")),
            OsString::from("source"),
            OsString::from("dest"),
        ]);
        assert!(
            result.is_ok(),
            "--protocol={version} should be accepted but was rejected"
        );
    }
}

#[test]
fn parse_args_accepts_minimum_protocol_version() {
    // 28 is the minimum accepted version
    let parsed = parse_args([
        OsString::from(RSYNC),
        OsString::from("--protocol=28"),
        OsString::from("source"),
        OsString::from("dest"),
    ])
    .expect("protocol 28 should be accepted");
    assert_eq!(parsed.protocol, Some(OsString::from("28")));
}

#[test]
fn parse_args_accepts_maximum_protocol_version() {
    // 32 is the maximum accepted version
    let parsed = parse_args([
        OsString::from(RSYNC),
        OsString::from("--protocol=32"),
        OsString::from("source"),
        OsString::from("dest"),
    ])
    .expect("protocol 32 should be accepted");
    assert_eq!(parsed.protocol, Some(OsString::from("32")));
}
