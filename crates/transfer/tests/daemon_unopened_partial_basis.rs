//! A push client that names a partial-dir basis the daemon receiver cannot
//! open is refused when in-place partial updates were negotiated, and falls
//! back to a no-basis update otherwise, as rsync 3.5.2 does.
//!
//! The client below is the rsync 3.5.2 testsuite's forging sender
//! (`rsync_proto.DaemonClient.run_forged_transfer`) reduced to one file: it
//! answers every request for the file with an `FNAMECMP_PARTIAL_DIR` basis
//! tag, a literal payload and an all-zero whole-file checksum. The partial-dir
//! file does not exist, so the receiver's basis open fails.
//!
//! Measured against rsync 3.5.2 with the same client: with `I` in the `-e`
//! capabilities the daemon logs `rsync: refusing unconfined partial basis for
//! keep` and exits with code 2; without it the daemon takes the destination
//! name as the basis name with no basis open, and the forged checksum then
//! fails verification.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/compat.c:747`, `:798-799` - the `I` capability sets
//!   `inplace_partial`.
//! - `rsync-3.5.2/receiver.c:1012`, `:1019-1020` - the partial-dir basis names
//!   `partialptr`.
//! - `rsync-3.5.2/receiver.c:1109-1123` - the refusal and the fallback.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::time::Duration;

use tempfile::TempDir;
use test_support::oc_daemon::OcDaemon;

/// One regular-file entry `keep` (mode 0644, 38 bytes), then the end-of-list
/// byte, as `rsync_proto.FileEntry` encodes them at protocol 30.
const FLIST: [u8; 18] = [
    0x18, 0x04, 0x6b, 0x65, 0x65, 0x70, 0x00, 0x26, 0x00, 0x65, 0x00, 0xf1, 0x53, 0xa4, 0x81, 0x00,
    0x00, 0x00,
];
const MPLEX_BASE: u8 = 7;
const NDX_DONE: i32 = -1;
const ITEM_BASIS_TYPE_FOLLOWS: u16 = 1 << 11;
const ITEM_XNAME_FOLLOWS: u16 = 1 << 12;
const FNAMECMP_PARTIAL_DIR: u8 = 0x81;
const CF_INPLACE_PARTIAL_DIR: u32 = 1 << 6;
/// The two transfer phases, then the end of the transfer.
const MAX_PHASE: u32 = 2;
/// Guards against a hung daemon; not a timing assertion.
const HANG_GUARD: Duration = Duration::from_secs(60);

/// The sending half of a demultiplexed protocol-30 daemon connection.
struct ForgingClient {
    sock: TcpStream,
    reader: BufReader<TcpStream>,
    inbound: Vec<u8>,
    prev_in: i32,
    prev_out: i32,
}

impl ForgingClient {
    /// `@RSYNCD` handshake for module `data`, then the server argv. Returns
    /// the client and the negotiated compat flags.
    fn connect(port: u16, caps: &str) -> (Self, u32) {
        let sock = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        sock.set_read_timeout(Some(HANG_GUARD))
            .expect("read timeout");
        let mut reader = BufReader::new(sock.try_clone().expect("clone socket"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("greeting");
        let mut client = Self {
            sock,
            reader,
            inbound: Vec::new(),
            prev_in: -1,
            prev_out: -1,
        };
        client.send_raw(b"@RSYNCD: 30.0\ndata\n");
        loop {
            line.clear();
            client.reader.read_line(&mut line).expect("module reply");
            assert!(!line.is_empty(), "daemon closed before OK");
            if line.starts_with("@RSYNCD: OK") {
                break;
            }
        }
        let mut argv = Vec::new();
        for arg in [
            "--server",
            caps,
            "--no-whole-file",
            "--partial-dir=.p",
            ".",
            "dest/",
        ] {
            argv.extend_from_slice(arg.as_bytes());
            argv.push(0);
        }
        argv.push(0);
        client.send_raw(&argv);
        let compat = client.read_raw_varint();
        let mut seed = [0u8; 4];
        client.reader.read_exact(&mut seed).expect("checksum seed");
        (client, compat)
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.sock.write_all(bytes).expect("send");
    }

    fn send_data(&mut self, payload: &[u8]) {
        let len = u32::try_from(payload.len()).expect("small payload");
        let header = (u32::from(MPLEX_BASE) << 24) | len;
        let mut frame = header.to_le_bytes().to_vec();
        frame.extend_from_slice(payload);
        self.send_raw(&frame);
    }

    /// io.c `read_varint()`: the leading one bits of the first byte count the
    /// extra bytes.
    fn read_raw_varint(&mut self) -> u32 {
        let mut first = [0u8; 1];
        self.reader.read_exact(&mut first).expect("varint");
        let extra = first[0].leading_ones() as usize;
        let mut bytes = [0u8; 4];
        self.reader
            .read_exact(&mut bytes[..extra])
            .expect("varint tail");
        let high = u32::from(first[0]) & ((1u32 << (8 - extra)) - 1);
        u32::from_le_bytes(bytes) | (high << (8 * extra))
    }

    /// Next `MSG_DATA` byte, or `None` once the daemon closed the stream.
    fn data_byte(&mut self) -> Option<u8> {
        while self.inbound.is_empty() {
            let mut header = [0u8; 4];
            if self.reader.read_exact(&mut header).is_err() {
                return None;
            }
            let header = u32::from_le_bytes(header);
            let mut payload = vec![0u8; (header & 0x00ff_ffff) as usize];
            if self.reader.read_exact(&mut payload).is_err() {
                return None;
            }
            if (header >> 24) as u8 == MPLEX_BASE {
                self.inbound = payload;
                self.inbound.reverse();
            }
        }
        self.inbound.pop()
    }

    fn data(&mut self, n: usize) -> Option<Vec<u8>> {
        (0..n).map(|_| self.data_byte()).collect()
    }

    /// io.c `read_ndx()` for non-negative indexes and `NDX_DONE`.
    fn read_ndx(&mut self) -> Option<i32> {
        let b0 = self.data_byte()?;
        if b0 == 0 {
            return Some(NDX_DONE);
        }
        let num = if b0 == 0xFE {
            let b = self.data(2)?;
            if b[0] & 0x80 != 0 {
                let rest = self.data(2)?;
                i32::from_le_bytes([b[1], rest[0], rest[1], b[0] & 0x7f])
            } else {
                (i32::from(b[0]) << 8) + i32::from(b[1]) + self.prev_in
            }
        } else {
            i32::from(b0) + self.prev_in
        };
        self.prev_in = num;
        Some(num)
    }

    /// io.c `write_ndx()` for a non-negative index.
    fn ndx_bytes(&mut self, ndx: i32) -> Vec<u8> {
        let diff = ndx - self.prev_out;
        self.prev_out = ndx;
        if (1..0xFE).contains(&diff) {
            vec![diff as u8]
        } else if !(0..=0x7FFF).contains(&diff) {
            let b = ndx.to_le_bytes();
            vec![0xFE, b[3] | 0x80, b[0], b[1], b[2]]
        } else {
            vec![0xFE, (diff >> 8) as u8, diff as u8]
        }
    }

    /// Plays the forging sender until the last phase ends or the daemon
    /// closes the stream, then drains it. With `end_after_response` the
    /// client closes its side after the first forged response: everything
    /// the receiver needs for that file is already sent, and the end of
    /// input lets the daemon session finish without waiting for the client.
    fn run_forged_transfer(&mut self, end_after_response: bool) {
        self.send_data(&FLIST);
        let mut phase = 0;
        while let Some(ndx) = self.read_ndx() {
            if ndx == NDX_DONE {
                self.send_data(&[0]);
                phase += 1;
                if phase > MAX_PHASE {
                    break;
                }
                continue;
            }
            let Some(iflags) = self.data(2) else { break };
            let iflags = u16::from_le_bytes([iflags[0], iflags[1]]);
            if iflags & ITEM_BASIS_TYPE_FOLLOWS != 0 && self.data(1).is_none() {
                break;
            }
            if iflags & ITEM_XNAME_FOLLOWS != 0 {
                let Some(len) = self.data(1) else { break };
                if self.data(usize::from(len[0])).is_none() {
                    break;
                }
            }
            let Some(sum_head) = self.data(16) else { break };
            let count = u32::from_le_bytes(sum_head[..4].try_into().expect("4 bytes"));
            let s2length = u32::from_le_bytes(sum_head[8..12].try_into().expect("4 bytes"));
            if self.data((count * (4 + s2length)) as usize).is_none() {
                break;
            }
            let mut out = self.ndx_bytes(ndx);
            let flags = iflags | ITEM_BASIS_TYPE_FOLLOWS | ITEM_XNAME_FOLLOWS;
            out.extend_from_slice(&flags.to_le_bytes());
            out.push(FNAMECMP_PARTIAL_DIR);
            out.extend_from_slice(&[4, b'k', b'e', b'e', b'p']);
            out.extend_from_slice(&sum_head);
            if count > 0 {
                out.extend_from_slice(&(-1i32).to_le_bytes());
            }
            out.extend_from_slice(&1u32.to_le_bytes());
            out.push(b'X');
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&[0; 16]);
            self.send_data(&out);
            if end_after_response {
                self.sock
                    .shutdown(Shutdown::Write)
                    .expect("close the client side");
                break;
            }
        }
        let mut sink = [0u8; 4096];
        while matches!(self.reader.read(&mut sink), Ok(n) if n > 0) {}
    }
}

/// Runs the forged push against an oc daemon and returns its compat flags
/// and log. With `partial` the partial-dir file `dest/.p/keep` exists, so the
/// receiver's basis open succeeds.
fn forged_push(caps: &str, end_after_response: bool, partial: Option<&[u8]>) -> (u32, String) {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    fs::create_dir_all(root.join("mod/dest")).expect("mkdir module");
    if let Some(bytes) = partial {
        fs::create_dir_all(root.join("mod/dest/.p")).expect("mkdir partial dir");
        fs::write(root.join("mod/dest/.p/keep"), bytes).expect("write partial file");
    }
    let log = root.join("rsyncd.log");
    let config = root.join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "pid file = {pid}\nlog file = {log}\nuse chroot = false\n[data]\npath = {path}\nread only = false\n",
            pid = root.join("rsyncd.pid").display(),
            log = log.display(),
            path = root.join("mod").display(),
        ),
    )
    .expect("write daemon config");
    let daemon = OcDaemon::builder(&config)
        .spawn()
        .expect("start the daemon");
    let (mut client, compat) = ForgingClient::connect(daemon.port(), caps);
    client.run_forged_transfer(end_after_response);
    drop(client);
    drop(daemon);
    (compat, read_log(&log))
}

fn read_log(log: &Path) -> String {
    fs::read_to_string(log).unwrap_or_default()
}

/// WHY: the partial-dir file is the basis upstream names, and a daemon that
/// let the client rewrite partial files in place must not take an unopened
/// one silently - it refuses the peer with code 2.
#[test]
fn daemon_with_inplace_partial_refuses_an_unopened_partial_basis() {
    let (compat, log) = forged_push("-le.LsfxCIu", true, None);
    assert_ne!(
        compat & CF_INPLACE_PARTIAL_DIR,
        0,
        "I negotiated: {compat:#x}"
    );
    assert!(
        log.contains("rsync: refusing unconfined partial basis for keep"),
        "refusal line missing:\n{log}"
    );
    assert!(
        log.contains("protocol incompatibility (code 2)"),
        "exit code 2 missing:\n{log}"
    );
    assert!(!log.contains("failed verification"), "{log}");
}

/// WHY: without in-place partial updates the daemon falls back to a
/// no-basis update, so the transfer goes on to verify the forged data.
#[test]
fn daemon_without_inplace_partial_falls_back_to_no_basis() {
    let (compat, log) = forged_push("-le.LsfxCu", false, None);
    assert_eq!(
        compat & CF_INPLACE_PARTIAL_DIR,
        0,
        "I not negotiated: {compat:#x}"
    );
    assert!(!log.contains("refusing unconfined partial basis"), "{log}");
    assert!(log.contains("keep failed verification"), "{log}");
}

/// WHY: the refusal is only for a partial-dir basis that did not open. When
/// the partial-dir file exists, an in-place daemon takes it as the basis and
/// the transfer goes on to verify the forged data.
///
/// upstream: receiver.c:1109 - the refusal is inside `if (fd1 == -1)`
#[test]
fn daemon_with_inplace_partial_takes_an_opened_partial_basis() {
    let (compat, log) = forged_push("-le.LsfxCIu", false, Some(&[b'p'; 38]));
    assert_ne!(
        compat & CF_INPLACE_PARTIAL_DIR,
        0,
        "I negotiated: {compat:#x}"
    );
    assert!(!log.contains("refusing unconfined partial basis"), "{log}");
    assert!(!log.contains("protocol incompatibility"), "{log}");
    assert!(log.contains("keep failed verification"), "{log}");
}
