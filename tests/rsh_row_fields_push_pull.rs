//! The optional fields of a transfer row on a push and a pull.
//!
//! A `--fuzzy` transfer with `-X` puts all three behind one row: the basis
//! type, the basis name and the xattr values too long for the file list. The
//! receiver reads them in that order (rsync.c:404-431, receiver.c:913-915); one
//! field read out of place breaks the rest of the stream.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;

use filetime::FileTime;
use test_support::file_times::set_file_mtime;

const OC_RSYNC: &str = env!("CARGO_BIN_EXE_oc-rsync");
const FILES: usize = 3;

fn payload(index: usize, last: &str) -> String {
    format!("{}{last}", format!("line of file {index}\n").repeat(3000))
}

fn seed(root: &Path) {
    for side in ["src", "dst"] {
        fs::create_dir(root.join(side)).expect("mkdir");
    }
    for index in 0..FILES {
        let new = root.join(format!("src/report-{index}-b.txt"));
        fs::write(&new, payload(index, "new end\n")).expect("write source");
        xattr::set(&new, "user.note", &[b'0' + index as u8; 300]).expect("set xattr");
        let old = root.join(format!("dst/report-{index}-a.txt"));
        fs::write(&old, payload(index, "old end\n")).expect("write basis");
        set_file_mtime(&old, FileTime::from_unix_time(1_500_000_000, 0)).expect("stamp");
    }
}

#[test]
fn a_fuzzy_basis_name_and_long_xattrs_travel_together() {
    let upstream = test_support::require_upstream_rsync(test_support::UpstreamVersion::V3_5_2)
        .map(|upstream| upstream.binary().display().to_string());
    for remote in std::iter::once(OC_RSYNC.to_owned()).chain(upstream) {
        for protocol in [30, 31, 32] {
            for pull in [false, true] {
                let root = tempfile::TempDir::new().expect("temp dir");
                let root = root.path();
                seed(root);
                fs::write(root.join("rsh"), "shift\nexec \"$@\"\n").expect("write rsh");
                let host = |side: &str| format!("h:{}/{side}/", root.display());
                let operands = if pull {
                    [host("src"), "dst/".to_owned()]
                } else {
                    ["src/".to_owned(), host("dst")]
                };
                let out = Command::new(OC_RSYNC)
                    .current_dir(root)
                    .args(["-rltX", "--fuzzy", "--no-whole-file", "--stats"])
                    .args(["-e", "sh rsh", &format!("--rsync-path={remote}")])
                    .arg(format!("--protocol={protocol}"))
                    .args(operands)
                    .output()
                    .expect("spawn");
                let cell = format!("{remote}, protocol {protocol}, pull: {pull}: {out:?}");
                assert_eq!(out.status.code(), Some(0), "{cell}");
                let stats = String::from_utf8_lossy(&out.stdout);
                assert!(
                    !stats.contains("Matched data: 0 bytes"),
                    "no basis was used: {cell}"
                );
                for index in 0..FILES {
                    let copy = root.join(format!("dst/report-{index}-b.txt"));
                    assert_eq!(
                        fs::read_to_string(&copy).expect("read copy"),
                        payload(index, "new end\n"),
                        "{cell}"
                    );
                    assert_eq!(
                        xattr::get(&copy, "user.note").expect("get xattr"),
                        Some(vec![b'0' + index as u8; 300]),
                        "{cell}"
                    );
                }
            }
        }
    }
}

/// Replaces the first `from` in what the sending side writes with `to`, which
/// has the same length, so that the frames around it stay whole.
struct Damage {
    what: &'static str,
    from: Vec<u8>,
    to: Vec<u8>,
    cause: &'static str,
}

/// A row's basis name is a length and the name; an xattr value is a step to its
/// number, its length and its bytes, 300 being `81 2c` on the wire.
fn damages() -> Vec<Damage> {
    let name = b"\x0ereport-0-a.txt".to_vec();
    let first = [&[1, 0x81, 0x2c][..], b"0000"].concat();
    let second = [&[1, 0x81, 0x2c][..], b"zzzz"].concat();
    let over = |from: &[u8], at: usize, bytes: &[u8]| {
        let mut to = from.to_vec();
        to[at..at + bytes.len()].copy_from_slice(bytes);
        to
    };
    vec![
        Damage {
            what: "longest name length",
            to: over(&name, 0, b"\xff\xff"),
            from: name.clone(),
            cause: "over-long vstring received (32767 > 4095)",
        },
        Damage {
            what: "name one byte too long",
            to: over(&name, 0, b"\x90\x00"),
            from: name,
            cause: "over-long vstring received (4096 > 4095)",
        },
        Damage {
            what: "negative xattr length",
            to: over(&first, 1, b"\xf0\xff\xff\xff\xff"),
            from: first.clone(),
            cause: "wire size xattr datum_len out of range: -1 > 2147483647 [receiver]",
        },
        Damage {
            what: "xattr length above 128 MiB",
            to: over(&first, 1, b"\xf0\x01\x00\x00\x08"),
            from: first,
            cause: "xattr datum_len exceeds per-value limit [receiver]",
        },
        Damage {
            what: "xattr number above the largest",
            to: over(&second, 0, b"\xf0\xff\xff\xff\x7f"),
            from: second,
            cause: "xattr rel_pos accumulation overflow [receiver]",
        },
    ]
}

/// Copies the sender's bytes from one FIFO to the other and damages them once.
/// Returns whether the field was found.
fn relay(root: &Path, damage: &Damage) -> bool {
    let mut from = fs::File::open(root.join("sent")).expect("open the sender's end");
    let mut to = fs::File::create(root.join("damaged")).expect("open the receiver's end");
    let mut found = false;
    let mut buffer = vec![0; 1 << 16];
    loop {
        let len = from.read(&mut buffer).expect("read from the sender");
        if len == 0 {
            return found;
        }
        let bytes = &mut buffer[..len];
        if !found
            && let Some(at) = bytes
                .windows(damage.from.len())
                .position(|window| window == damage.from)
        {
            bytes[at..at + damage.to.len()].copy_from_slice(&damage.to);
            found = true;
        }
        if to.write_all(bytes).is_err() {
            // The receiver has given up; let the sender finish.
            return found;
        }
    }
}

/// A sending peer whose row holds a size the receiver must not use. The refusal
/// is the receiver's, on a push and on a pull: its line, and code 2.
#[test]
fn a_peer_with_a_damaged_row_field_is_refused_like_upstream() {
    let upstream = test_support::require_upstream_rsync(test_support::UpstreamVersion::V3_5_2)
        .map(|upstream| upstream.binary().display().to_string());
    for damage in damages() {
        for pull in [false, true] {
            let refusal = |receiver: &str| {
                let root = tempfile::TempDir::new().expect("temp dir");
                let root = root.path();
                seed(root);
                for index in 0..FILES {
                    let new = root.join(format!("src/report-{index}-b.txt"));
                    xattr::set(&new, "user.zone", &[b'z'; 300]).expect("set xattr");
                }
                // A shell gives a background job /dev/null for its input, so
                // the connection is kept open as descriptor 3.
                let rsh = if pull {
                    "shift\nexec 3<&0\n\"$@\" <&3 >sent &\nexec cat damaged 3<&-\n"
                } else {
                    "shift\nexec 3<&0\ncat <&3 >sent 2>/dev/null &\nexec \"$@\" <damaged 3<&-\n"
                };
                fs::write(root.join("rsh"), rsh).expect("write rsh");
                let fifos = Command::new("mkfifo")
                    .current_dir(root)
                    .args(["sent", "damaged"])
                    .status()
                    .expect("mkfifo");
                assert!(fifos.success());
                let (client, remote) = if pull {
                    (receiver, OC_RSYNC)
                } else {
                    (OC_RSYNC, receiver)
                };
                let host = |side: &str| format!("h:{}/{side}/", root.display());
                let operands = if pull {
                    [host("src"), "dst/".to_owned()]
                } else {
                    ["src/".to_owned(), host("dst")]
                };
                let (found, out) = std::thread::scope(|scope| {
                    let relay = scope.spawn(|| relay(root, &damage));
                    let out = Command::new(client)
                        .current_dir(root)
                        .args(["-rltX", "--fuzzy", "--no-whole-file"])
                        .args(["-e", "sh rsh", &format!("--rsync-path={remote}")])
                        .args(operands)
                        .output()
                        .expect("spawn");
                    (relay.join().expect("relay"), out)
                });
                let cell = format!("{}, pull: {pull}, receiver {receiver}", damage.what);
                assert!(found, "the field was not sent: {cell}: {out:?}");
                assert!(
                    !root.join("dst/report-0-b.txt").exists(),
                    "the damaged file was written: {cell}"
                );
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                assert!(
                    stderr.lines().any(|line| line == damage.cause),
                    "{cell}: {stderr}"
                );
                assert!(
                    stderr.contains("protocol incompatibility (code 2)"),
                    "{cell}: {stderr}"
                );
                (out.status.code(), stderr)
            };
            let (code, stderr) = refusal(OC_RSYNC);
            assert_eq!(code, Some(2), "{}, pull: {pull}: {stderr}", damage.what);
            if let Some(upstream) = &upstream {
                let (theirs, their_stderr) = refusal(upstream);
                assert_eq!(
                    code, theirs,
                    "{}, pull: {pull}\noc: {stderr}\n3.5.2: {their_stderr}",
                    damage.what
                );
            }
        }
    }
}
