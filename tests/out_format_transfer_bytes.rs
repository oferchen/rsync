//! `%b` and `%c` print the bytes the logging role moved for the file, not the
//! file's length.
//!
//! upstream: log.c:984-991 - for a transferred entry `%b` is the sender's
//! `total_data_written` or the receiver's `total_data_read`, and `%c` the
//! other counter, both counted from `remember_initial_stats()` (sender.c:696,
//! receiver.c:1069). A sender therefore prints the echoed index and iflags, the
//! sum head, the token stream and the file sum for `%b`, and the sum head it
//! read for `%c`; a receiver prints the sum head, token stream and file sum
//! for `%b` and 0 for `%c`. Under `-z` the token stream is the compressed one.
//! `%l` is always the file's length.
//!
//! The expected numbers were measured with rsync 3.5.2 on this fixture
//! (`-rt --out-format='%n|%b|%c|%l'`, xxh128 file sums):
//!
//! | file     | `%l`    | push `%b`,`%c` | pull `%b`,`%c` |
//! |----------|---------|----------------|----------------|
//! | empty    | 0       | 39, 16         | 36, 0          |
//! | tiny     | 3       | 46, 16         | 43, 0          |
//! | text.txt | 2435595 | 2435934, 16    | 2435931, 0     |
//!
//! and with `-n` every `%b` and `%c` is 0. Under `-z --compress-choice=zlib`
//! 3.5.2 prints 36 (push) and 33 (pull) for `empty`, and 227497 / 227494 for
//! `text.txt`. The compressed size of `text.txt` depends on the deflate
//! implementation, so only its relation to the file length and between the
//! two roles is pinned here.
//!
//! A local copy has no wire to count and is not pinned to these numbers: it
//! prints the file data it copied for `%b`. Only its dry run is covered here.
//!
//! `text.txt` is 40000 lines, line `n` (from 1) being
//! `line {n:06} the quick brown fox jumps over the lazy dog {(n * 7919) % 10007}`.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const FORMAT: &str = "%n|%b|%c|%l";
const TEXT_LEN: u64 = 2_435_595;

fn oc_rsync_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn write_rsh_shim(dir: &Path) -> PathBuf {
    let script = dir.join("fake_rsh.sh");
    fs::write(
        &script,
        "#!/bin/sh\n\
         while [ $# -gt 0 ]; do\n\
         case \"$1\" in\n\
         -*) shift ;;\n\
         *) break ;;\n\
         esac\n\
         done\n\
         shift || true\n\
         exec \"$@\"\n",
    )
    .expect("write rsh shim");
    let mut perms = fs::metadata(&script).expect("stat shim").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).expect("chmod shim");
    script
}

fn text_fixture() -> String {
    let mut text = String::new();
    for n in 1..=40_000u32 {
        writeln!(
            text,
            "line {n:06} the quick brown fox jumps over the lazy dog {}",
            (n * 7919) % 10007
        )
        .expect("format line");
    }
    assert_eq!(text.len() as u64, TEXT_LEN, "fixture generator drifted");
    text
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    shim: PathBuf,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::create_dir_all(root.join("dst")).expect("create dst");
    fs::write(root.join("src/empty"), b"").expect("write empty");
    fs::write(root.join("src/tiny"), b"abc").expect("write tiny");
    fs::write(root.join("src/text.txt"), text_fixture()).expect("write text");
    let shim = write_rsh_shim(&root);
    Fixture {
        _temp: temp,
        root,
        shim,
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Local,
    Push,
    Pull,
}

/// `(%b, %c, %l)` per `%n`.
type Rows = BTreeMap<String, (u64, u64, u64)>;

fn parse_rows(text: &str) -> Rows {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.rsplitn(4, '|');
            let length = fields.next()?.parse().ok()?;
            let checksummed = fields.next()?.parse().ok()?;
            let transferred = fields.next()?.parse().ok()?;
            let name = fields.next()?;
            let name = name.rsplit(' ').next().unwrap_or(name);
            Some((name.to_owned(), (transferred, checksummed, length)))
        })
        .collect()
}

/// Runs `-rt` plus `extra` from `src/` into the empty `dst/` and returns the
/// run's stdout.
fn run(fx: &Fixture, mode: Mode, extra: &[&str]) -> String {
    let binary = oc_rsync_binary();
    let src = format!("{}/src/", fx.root.display());
    let dst = format!("{}/dst/", fx.root.display());
    let mut runner = test_support::OcRsyncCliRunner::new()
        .binary(&binary)
        .arg("-rt")
        .arg(format!("--out-format={FORMAT}"))
        .args(extra);
    let (src, dst) = match mode {
        Mode::Local => (src, dst),
        Mode::Push => (src, format!("lhost:{dst}")),
        Mode::Pull => (format!("lhost:{src}"), dst),
    };
    if !matches!(mode, Mode::Local) {
        runner = runner
            .arg("--rsh")
            .arg(&fx.shim)
            .arg("--rsync-path")
            .arg(&binary);
    }
    let out = runner
        .arg(src)
        .arg(dst)
        .run()
        .expect("transfer did not finish");
    assert_eq!(
        out.status,
        Some(0),
        "stderr was: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn rows(mode: Mode, extra: &[&str]) -> Rows {
    parse_rows(&run(&fixture(), mode, extra))
}

fn assert_row(rows: &Rows, name: &str, expected: (u64, u64, u64)) {
    assert_eq!(
        rows.get(name).copied(),
        Some(expected),
        "{name}: (%b, %c, %l) in {rows:?}"
    );
}

#[test]
fn a_push_prints_what_the_sender_wrote_and_read() {
    let rows = rows(Mode::Push, &[]);
    assert_row(&rows, "empty", (39, 16, 0));
    assert_row(&rows, "tiny", (46, 16, 3));
    assert_row(&rows, "text.txt", (2_435_934, 16, TEXT_LEN));
}

#[test]
fn a_pull_prints_what_the_receiver_read_and_no_checksum_bytes() {
    let rows = rows(Mode::Pull, &[]);
    assert_row(&rows, "empty", (36, 0, 0));
    assert_row(&rows, "tiny", (43, 0, 3));
    assert_row(&rows, "text.txt", (2_435_931, 0, TEXT_LEN));
}

/// upstream: sender.c:698-699 / receiver.c:1071-1072 - a dry run logs the item
/// straight after `remember_initial_stats()`, so nothing has been counted.
/// `%l` keeps the row from passing for a build that printed no numbers.
#[test]
fn a_dry_run_prints_zero_for_both_counts() {
    for mode in [Mode::Local, Mode::Push, Mode::Pull] {
        let rows = rows(mode, &["-n"]);
        assert_row(&rows, "empty", (0, 0, 0));
        assert_row(&rows, "tiny", (0, 0, 3));
        assert_row(&rows, "text.txt", (0, 0, TEXT_LEN));
    }
}

/// Under `-z` the count is the compressed token stream: far below the file's
/// length, and the sender's exceeds the receiver's by the index and iflags it
/// echoes (3 bytes), exactly as 3.5.2's 227497 and 227494 do.
#[test]
fn a_compressed_transfer_prints_the_compressed_count() {
    let zlib = ["-z", "--compress-choice=zlib"];
    let push = rows(Mode::Push, &zlib);
    let pull = rows(Mode::Pull, &zlib);

    assert_row(&push, "empty", (36, 16, 0));
    assert_row(&pull, "empty", (33, 0, 0));

    let (pushed, push_checksummed, push_length) = push["text.txt"];
    let (pulled, pull_checksummed, pull_length) = pull["text.txt"];
    assert_eq!((push_checksummed, push_length), (16, TEXT_LEN));
    assert_eq!((pull_checksummed, pull_length), (0, TEXT_LEN));
    assert!(
        pulled > 0 && pulled < TEXT_LEN / 4,
        "%b is not the compressed count: {pulled}"
    );
    assert_eq!(pushed, pulled + 3);
}

/// `--log-file-format` renders the same numbers as `--out-format`.
#[test]
fn the_log_file_format_prints_the_same_counts() {
    let fx = fixture();
    let log = fx.root.join("transfer.log");
    let log_file = format!("--log-file={}", log.display());
    let log_format = format!("--log-file-format={FORMAT}");
    for (mode, expected) in [(Mode::Push, (2_435_934, 16)), (Mode::Pull, (2_435_931, 0))] {
        fs::remove_dir_all(fx.root.join("dst")).expect("clear dst");
        fs::create_dir_all(fx.root.join("dst")).expect("create dst");
        fs::write(&log, b"").expect("reset log");
        run(&fx, mode, &[log_file.as_str(), log_format.as_str()]);
        let logged = parse_rows(&fs::read_to_string(&log).expect("read log"));
        assert_row(&logged, "text.txt", (expected.0, expected.1, TEXT_LEN));
    }
}
