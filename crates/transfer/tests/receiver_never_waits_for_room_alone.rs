//! The receiving side never waits for room for its requests without watching for
//! file data.
//!
//! One thread writes the requests and reads the data. The block sums of the files
//! asked for here are far larger than the connection holds, and the sender does
//! not read them while it writes. If the receiving side then waited for room
//! alone, both would wait for ever. The connection of this test ends such a wait
//! with an error, so a regression fails at once and does not hang.
//!
//! upstream: io.c `perform_io()` polls the input whenever its buffer has room;
//! main.c do_recv() has a process for each direction.

#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Duration;

use fast_io::transport::{FdTransport, Readiness, Transport};
use protocol::ProtocolVersion;
use transfer::{
    ServerConfig, ServerRole, ServerStats, ServerTransferHooks, perform_handshake_with_max,
    run_server_over_transport,
};

const FILES: u32 = 100;
const SIZE: usize = 128 * 1024;
/// 2,048 blocks a file make a request of 12 KB, and 64 of them may be on the way.
const BLOCK: u32 = 64;

/// A connection that refuses to wait for room alone.
struct WatchesInput(FdTransport<UnixStream>);

impl Transport for WatchesInput {
    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        self.0.try_read(buf)
    }

    fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
        self.0.try_write(buf)
    }

    fn wait(
        &mut self,
        input: bool,
        output: bool,
        timeout: Option<Duration>,
    ) -> io::Result<Readiness> {
        if output && !input {
            return Err(io::Error::other("a wait for room alone"));
        }
        self.0.wait(input, output, timeout)
    }
}

/// Bytes that depend on `seed` and repeat nowhere.
fn content(seed: u32) -> Vec<u8> {
    let mut state = u64::from(seed) + 1;
    let mut data = Vec::with_capacity(SIZE);
    while data.len() < SIZE {
        // splitmix64
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut word = state;
        word = (word ^ (word >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        data.extend_from_slice(&(word ^ (word >> 31)).to_le_bytes());
    }
    data
}

/// Runs one side: the version exchange, then the transfer. The receiver's
/// connection is the one that is watched.
fn run_side(config: ServerConfig, mut socket: UnixStream) -> io::Result<ServerStats> {
    let mut output = socket.try_clone()?;
    let handshake = perform_handshake_with_max(&mut socket, &mut output, ProtocolVersion::V32)?;
    drop(output);
    let socket = FdTransport::socket(socket)?;
    let transport: Box<dyn Transport> = match config.role {
        ServerRole::Receiver => Box::new(WatchesInput(socket)),
        ServerRole::Generator => Box::new(socket),
    };
    run_server_over_transport(config, handshake, transport, ServerTransferHooks::default())
}

#[test]
fn large_requests_never_make_the_receiver_wait_for_room_alone() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (temp.path().join("src"), temp.path().join("dst"));
    for (dir, seeds) in [(&src, 0), (&dst, FILES)] {
        fs::create_dir(dir).expect("create dir");
        for n in 0..FILES {
            fs::write(dir.join(format!("f{n}")), content(seeds + n)).expect("write file");
        }
    }

    let mut source = src.into_os_string();
    source.push("/");
    let sender = ServerConfig::from_flag_string_and_args(
        ServerRole::Generator,
        "-rIe.LsfxCIvu".to_owned(),
        vec![source],
    )
    .expect("sender config");
    let mut receiver = ServerConfig::from_flag_string_and_args(
        ServerRole::Receiver,
        "-rIe.LsfxCIvu".to_owned(),
        vec![OsString::from(dst.as_os_str())],
    )
    .expect("receiver config");
    receiver.connection.client_mode = true;
    receiver.block_size = NonZeroU32::new(BLOCK);

    let (ours, theirs) = UnixStream::pair().expect("socket pair");
    let sending = thread::spawn(move || run_side(sender, theirs).err());
    // A failure drops our end, which ends the sender as well.
    let received = run_side(receiver, ours);
    let send_error = sending.join().expect("sender thread");

    let stats = match received {
        Ok(ServerStats::Receiver(stats)) => stats,
        Ok(ServerStats::Generator(_)) => panic!("the receiver ran as the sender"),
        Err(error) => panic!("receiver: {error}"),
    };
    assert!(send_error.is_none(), "sender: {send_error:?}");
    assert!(
        stats.bytes_sent > 1_000_000,
        "the requests carried no block sums: {} bytes",
        stats.bytes_sent
    );
    for n in 0..FILES {
        let copied = fs::read(dst.join(format!("f{n}"))).expect("read copy");
        assert!(copied == content(n), "f{n} differs from its source");
    }
}
