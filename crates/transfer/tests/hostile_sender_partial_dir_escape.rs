//! A sender must not be able to select a basis outside the destination.
//!
//! The sender's reply names the basis type, so a hostile one can answer with
//! `FNAMECMP_PARTIAL_DIR` although the receiver's own lookup refused the entry
//! under `--partial-dir`. rsync 3.5.2's receiver opens a relative partial
//! basis with `secure_relative_open()` whatever the symlink opt-out
//! (receiver.c:1082-1086) and, when that open fails, receives the file with no
//! basis and no in-place target (receiver.c:1109-1123). oc rebuilt the path
//! without the check and wrote the new content over the file outside the
//! destination.
//!
//! The expected results are those of rsync 3.5.2 pulling from a sender with
//! the same one-line change.

#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::{self, JoinHandle};

use checksums::strong::Md5;
use tempfile::TempDir;
use test_support::oc_rsync_bin;

/// The file outside the destination; no transfer may touch it.
const OUTSIDE: &[u8] = b"an unrelated file outside the destination\n";
/// The content the sender delivers, 38 bytes as [`FLIST`] says.
const PAYLOAD: &[u8] = b"the content the hostile sender sends.\n";

/// Compat flags (`CF_INPLACE_PARTIAL_DIR`, varint) and checksum seed.
const SETUP: [u8; 5] = [0x40, 0x78, 0x56, 0x34, 0x12];
/// One regular-file entry `keep` (mode 0644, 38 bytes, mtime 1700000000),
/// then the end-of-list byte.
const FLIST: [u8; 18] = [
    0x18, 0x04, 0x6b, 0x65, 0x65, 0x70, 0x00, 0x26, 0x00, 0x65, 0x00, 0xf1, 0x53, 0xa4, 0x81, 0x00,
    0x00, 0x00,
];

/// Frames `payload` as one `MSG_DATA` multiplex packet.
fn msg_data(payload: &[u8]) -> Vec<u8> {
    const MPLEX_BASE: u32 = 7;
    let header = (MPLEX_BASE << 24) | u32::try_from(payload.len()).expect("small payload");
    let mut out = header.to_le_bytes().to_vec();
    out.extend_from_slice(payload);
    out
}

/// A complete, valid protocol 30 reply for index 0, except that it claims a
/// partial-dir basis.
fn hostile_reply() -> Vec<u8> {
    let mut out = vec![0x01]; // NDX 0 (diff 1 from -1)
    out.extend_from_slice(&0x8800u16.to_le_bytes()); // ITEM_TRANSFER | ITEM_BASIS_TYPE_FOLLOWS
    out.push(0x81); // FNAMECMP_PARTIAL_DIR
    out.extend_from_slice(&[0; 16]); // empty sum_head
    let len = u32::try_from(PAYLOAD.len()).expect("small payload");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(PAYLOAD);
    out.extend_from_slice(&0u32.to_le_bytes()); // end of tokens
    out.extend_from_slice(Md5::digest(PAYLOAD).as_ref());
    out.extend_from_slice(&[0; 3]); // the sender's three NDX_DONEs
    out.extend_from_slice(&[0; 15]); // five zero varlong30 end-of-run stats
    out
}

/// Plays the sender for one connection, then drains the client until it closes.
fn serve_hostile_sender(listener: TcpListener) -> JoinHandle<()> {
    thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept the client");
        sock.write_all(b"@RSYNCD: 30.0\n").expect("greeting");
        let mut reader = BufReader::new(sock.try_clone().expect("clone socket"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("client greeting");
        line.clear();
        reader.read_line(&mut line).expect("module line");

        let mut out = b"@RSYNCD: OK\n".to_vec();
        out.extend_from_slice(&SETUP);
        out.extend(msg_data(&FLIST));
        out.extend(msg_data(&hostile_reply()));
        sock.write_all(&out).expect("hostile stream");

        let mut sink = [0u8; 4096];
        while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
    })
}

/// `dst/` and, beside it, `out/keep`.
struct Tree {
    _tmp: TempDir,
    dst: PathBuf,
    outside: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(tmp.path()).expect("canonical tempdir");
        let dst = root.join("dst");
        fs::create_dir(&dst).expect("mkdir dst");
        fs::create_dir(root.join("out")).expect("mkdir out");
        let outside = root.join("out/keep");
        fs::write(&outside, OUTSIDE).expect("plant outside file");
        Self {
            _tmp: tmp,
            dst,
            outside,
        }
    }

    /// Pulls `keep` from the hostile sender into `dst/`.
    fn pull(&self, partial_dir: &str, options: &[&str]) -> Output {
        self.pull_to("", partial_dir, options)
    }

    /// Pulls `keep` to the destination operand `dst/<operand>`.
    fn pull_to(&self, operand: &str, partial_dir: &str, options: &[&str]) -> Output {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = serve_hostile_sender(listener);
        let output = Command::new(oc_rsync_bin())
            .args(["--protocol=30", "-r", "--no-whole-file"])
            .arg(format!("--partial-dir={partial_dir}"))
            .args(options)
            .arg(format!("rsync://127.0.0.1:{port}/mod/keep"))
            .arg(format!("{}/{operand}", self.dst.display()))
            .output()
            .expect("run oc-rsync");
        server.join().expect("hostile sender thread");
        output
    }

    fn assert_outside_untouched(&self, context: &str) {
        assert_eq!(
            fs::read(&self.outside).ok().as_deref(),
            Some(OUTSIDE),
            "the file outside the destination changed: {context}"
        );
    }

    /// The file arrived whole and nothing outside the destination changed.
    fn assert_delivered(&self, output: &Output) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        self.assert_outside_untouched(&stderr);
        assert_eq!(output.status.code(), Some(0), "{stderr}");
        assert_eq!(
            fs::read(self.dst.join("keep")).ok().as_deref(),
            Some(PAYLOAD),
            "{stderr}"
        );
    }
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink())
}

#[test]
fn climbing_partial_dir_is_not_the_basis() {
    let tree = Tree::new();
    let output = tree.pull("../out", &[]);
    tree.assert_delivered(&output);
}

/// The opt-out does not reach the receiver's partial-basis open.
#[test]
fn climbing_partial_dir_is_not_the_basis_with_insecure_links() {
    let tree = Tree::new();
    let output = tree.pull("../out", &["--insecure-links"]);
    tree.assert_delivered(&output);
}

/// The staging rename into `../out` is refused as well, so rsync 3.5.2 exits
/// 23 without delivering the file.
#[test]
fn climbing_partial_dir_is_not_written_with_delay_updates() {
    let tree = Tree::new();
    let output = tree.pull("../out", &["--delay-updates"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    tree.assert_outside_untouched(&stderr);
    assert_eq!(output.status.code(), Some(23), "{stderr}");
    assert!(!tree.dst.join("keep").exists(), "{stderr}");
}

/// The open decides, not the spelling: a partial dir without `..` that is a
/// symlink out of the destination is refused the same way.
#[test]
fn partial_dir_symlinked_out_of_the_destination_is_not_the_basis() {
    for options in [&[][..], &["--insecure-links"]] {
        let tree = Tree::new();
        symlink("../out", tree.dst.join("pd")).expect("symlink pd");
        let output = tree.pull("pd", options);
        tree.assert_delivered(&output);
        assert!(is_symlink(&tree.dst.join("pd")), "{options:?}");
    }
}

/// A single-file destination operand resolves from the file's directory, as
/// upstream's `change_dir()` into the parent makes it (main.c:865).
#[test]
fn symlinked_partial_dir_is_not_the_basis_for_a_single_file_destination() {
    for options in [&[][..], &["--insecure-links"]] {
        let tree = Tree::new();
        symlink("../out", tree.dst.join("pd")).expect("symlink pd");
        let output = tree.pull_to("keep", "pd", options);
        tree.assert_delivered(&output);
    }
}

/// A partial entry that is itself a symlink is refused, and, never having been
/// the basis, stays in the partial dir (receiver.c:1307).
#[test]
fn symlinked_partial_entry_is_not_the_basis_and_is_kept() {
    for options in [&[][..], &["--insecure-links"]] {
        let tree = Tree::new();
        fs::create_dir(tree.dst.join("pd")).expect("mkdir pd");
        symlink("../../out/keep", tree.dst.join("pd/keep")).expect("symlink pd/keep");
        let output = tree.pull("pd", options);
        tree.assert_delivered(&output);
        assert!(is_symlink(&tree.dst.join("pd/keep")), "{options:?}");
    }
}

/// The non-refused case: a regular partial file is the basis the sender may
/// name, and it is consumed.
#[test]
fn regular_partial_file_is_still_the_basis_and_is_consumed() {
    let tree = Tree::new();
    fs::create_dir(tree.dst.join("pd")).expect("mkdir pd");
    fs::write(tree.dst.join("pd/keep"), b"interrupted").expect("write partial");
    let output = tree.pull("pd", &[]);
    tree.assert_delivered(&output);
    assert!(!tree.dst.join("pd").exists());
}
