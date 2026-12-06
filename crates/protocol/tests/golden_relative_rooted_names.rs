//! Golden bytes: an absolute `--relative` operand's names cross the wire with
//! their leading slash.
//!
//! The file list below is what rsync 3.5.2 sends (captured from a
//! `--write-batch` push, protocol 33, compat flags 0x1fe) for
//! `rsync -tR /tmp/fanc-rel-27VyLi/abs/x host:dst/`: the three implied parent
//! directories and the file. Without a `/./` pivot the whole operand is the
//! name (flist.c:2887-2888 `fn = fbuf`), the sender never strips its root
//! (flist.c:3070 `flist_sort_and_clean(flist, 0)`), and the receiver strips it
//! only after its sort (flist.c:3316-3319, flist.c:3662-3674).
//!
//! The entry keeps the stripped name, which is the path the file lands at, and
//! carries the slash as [`FileEntry::is_rooted`].

use std::fmt::Write as _;
use std::io::{self, Cursor};

use protocol::flist::{FileEntry, FileListReader, FileListWriter};
use protocol::{CompatibilityFlags, ProtocolVersion};

/// 3.5.2's file list: `/tmp`, `/tmp/fanc-rel-27VyLi`,
/// `/tmp/fanc-rel-27VyLi/abs`, `/tmp/fanc-rel-27VyLi/abs/x`, end of list.
const UPSTREAM_FLIST: &str = concat!(
    "a119042f746d7001d8626bcd620bf0266ab238ff430000",
    "a13904102f66616e632d72656c2d323756794c690048036b72630bf0b2681238c0410000",
    "813914042f616273003c0069a53557ed410000",
    "80b818022f78000300a4810000",
    "0000",
);

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

fn protocol() -> (ProtocolVersion, CompatibilityFlags) {
    (
        ProtocolVersion::try_from(33u8).unwrap(),
        CompatibilityFlags::from_bits(0x1fe),
    )
}

/// Decodes the captured list as a receiver with or without `--relative`.
fn decode(relative: bool) -> io::Result<Vec<FileEntry>> {
    let (proto, compat) = protocol();
    let mut reader = FileListReader::with_compat_flags(proto, compat).with_relative_paths(relative);
    let bytes = hex(UPSTREAM_FLIST);
    let mut cursor = Cursor::new(bytes.as_slice());
    let mut entries = Vec::new();
    while let Some(entry) = reader.read_entry(&mut cursor)? {
        entries.push(entry);
    }
    assert_eq!(
        cursor.position() as usize,
        bytes.len(),
        "list fully consumed"
    );
    Ok(entries)
}

fn encode(entries: &[FileEntry]) -> String {
    let (proto, compat) = protocol();
    let mut writer = FileListWriter::with_compat_flags(proto, compat);
    let mut encoded = Vec::new();
    for entry in entries {
        writer.write_entry(&mut encoded, entry).unwrap();
    }
    writer.write_end(&mut encoded, None).unwrap();
    hex_of(&encoded)
}

/// A `--relative` receiver takes the rooted names, stores them stripped and
/// remembers the slash; a sender holding the same entries puts 3.5.2's bytes
/// back on the wire, prefix compression against the rooted previous name
/// included.
#[test]
fn rooted_names_match_upstream_3_5_2() {
    let entries = decode(true).expect("a --relative receiver accepts a leading slash");

    let stored: Vec<String> = entries
        .iter()
        .map(|e| String::from_utf8_lossy(&e.name_bytes()).into_owned())
        .collect();
    assert_eq!(
        stored,
        [
            "tmp",
            "tmp/fanc-rel-27VyLi",
            "tmp/fanc-rel-27VyLi/abs",
            "tmp/fanc-rel-27VyLi/abs/x",
        ],
        "the stored name is the stripped one, which is where the entry lands"
    );
    assert!(
        entries.iter().all(FileEntry::is_rooted),
        "every name arrived with a leading slash"
    );
    assert_eq!(encode(&entries), UPSTREAM_FLIST);
}

/// NON-VACUITY: the slash on the wire comes from the entry's rooted bit alone.
/// With the bit cleared, as a receiver clears it after its sort, the same
/// entries encode `tmp` - the three-byte name oc-rsync sent before it mirrored
/// 3.5.2 here.
#[test]
fn an_unrooted_name_is_sent_without_the_slash() {
    let mut entries = decode(true).expect("a --relative receiver accepts a leading slash");
    for entry in &mut entries {
        entry.set_rooted(false);
    }

    let encoded = encode(&entries);
    assert!(
        encoded.starts_with("a11903746d70"),
        "expected the first name to be the 3 bytes `tmp`: {encoded}"
    );
}

/// Without `--relative` the same list is refused at its first name, with
/// rsync 3.5.2's message (flist.c:1080-1083) and `RERR_UNSUPPORTED`.
#[test]
fn a_rooted_name_is_refused_without_relative() {
    let error = match decode(false) {
        Ok(_) => panic!("a leading slash must be refused without --relative"),
        Err(error) => error,
    };

    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert_eq!(
        error.to_string(),
        "ABORTING due to unsafe pathname from sender: /tmp"
    );
}
