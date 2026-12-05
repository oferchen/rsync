//! Wire-transcript capture for byte-neutrality gates.
//!
//! [`TranscriptRecorder`] wires an oc-rsync client invocation through the
//! `capture-rsh` teeing trampoline (`src/bin/capture-rsh.rs`) so the full
//! byte stream of BOTH directions of a client<->server transfer lands in two
//! files, then reads them back as a [`WireTranscript`] for byte-identity
//! comparison between two binaries or configurations. First consumer: the
//! lazy-flist gate that a staged producer change with its flag off is
//! byte-identical to the eager producer.
//!
//! # Normalization
//!
//! A raw transcript is comparable across runs only once the deliberately
//! variable protocol inputs are pinned. [`TranscriptRecorder::command`] owns
//! that set, so every consumer states the same baseline:
//!
//! - `--checksum-seed=<fixed>`: without it the server seeds from
//!   `time(NULL) ^ (getpid() << 6)` (upstream: compat.c:833
//!   setup_protocol()), which perturbs the seed word on the wire and every
//!   downstream checksum.
//! - `RSYNC_CHECKSUM_LIST` pinned to one value: the negotiation
//!   advertisement is read from this variable (upstream: compat.c:411-422
//!   getenv_nstr(), including the `&`-split of client/server halves), so an
//!   inherited value would move the advertised name list between arms.
//! - `RSYNC_COMPRESS_LIST` removed: same reader, compression side.
//! - `RSYNC_PROTECT_ARGS` removed: secluded args relocate the operand argv
//!   onto the wire itself, coupling the transcript to per-run tempdir names.
//! - `OC_CONSECUTIVE_MATCH` removed: an opt-in oc extension that changes the
//!   advertised `-e` capability letters and the signature layout.
//! - `OC_RSYNC_LAZY_FLIST` removed (staging flag) and `OC_RSYNC_PULL_INC_RECURSE`
//!   removed (override flag): leaves both in their default state, so a cell
//!   that wants an explicit arm re-sets it after `command()`.
//!
//! Fixture-side variance (file mtimes in the flist, quick-check outcomes)
//! is the caller's to pin: backdate every fixture entry to a fixed mtime.
//!
//! Two inputs cannot be pinned from outside:
//!
//! - Where a MSG_DATA frame ends follows peer timing: a sender flushes only
//!   when it is about to block on input (upstream: io.c perform_io()).
//!   Comparisons use [`WireTranscript::canonical`] / [`assert_same_wire`],
//!   which ignore those boundaries and nothing else.
//! - On a PULL the server sender ends its stream with `total_written`, which
//!   counts frame headers (io.c:977), and `flist_buildtime` /
//!   `flist_xfertime`, wall-clock milliseconds (main.c:357-358 handle_stats(),
//!   timed in flist.c:3016-3044 send_file_list()). A pull comparison masks
//!   them with [`WireTranscript::mask_pull_stats`].
//!
//! The trampoline is resolved through [`crate::workspace_bin`], so a missing
//! or stale `capture-rsh` build is a loud panic naming the path, never a
//! silent skip.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Environment variable naming the client-to-server capture file.
pub const TRANSCRIPT_C2S_ENV: &str = "OC_TRANSCRIPT_C2S";

/// Environment variable naming the server-to-client capture file.
pub const TRANSCRIPT_S2C_ENV: &str = "OC_TRANSCRIPT_S2C";

/// Fixed `--checksum-seed` value applied by [`TranscriptRecorder::command`].
pub const FIXED_CHECKSUM_SEED: u32 = 32761;

/// Fixed `RSYNC_CHECKSUM_LIST` applied to both arms of a comparison.
///
/// Any single value works; what matters is that BOTH arms advertise the same
/// list (upstream: compat.c:411-422 getenv_nstr()).
pub const FIXED_CHECKSUM_LIST: &str = "md5";

/// Tag of an `MSG_DATA` multiplex frame (upstream: rsync.h:211 `MPLEX_BASE`).
const MPLEX_BASE: u8 = 7;

/// Length of a multiplex frame header (upstream: io.c:1180 send_msg()).
const MPLEX_HEADER_LEN: usize = 4;

/// Encoded width of a `varlong30(x, 3)` field for `x < 2^23`.
///
/// upstream: io.c write_varlong() - with `min_bytes == 3` a value below
/// 2^23 (about 2.3 hours of milliseconds) is always exactly 3 bytes, head
/// byte below 0x80.
const VARLONG30_WIDTH: usize = 3;

/// The raw bytes of one transfer, split by direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireTranscript {
    /// Every byte the client wrote toward the server.
    pub client_to_server: Vec<u8>,
    /// Every byte the server wrote toward the client.
    pub server_to_client: Vec<u8>,
}

impl WireTranscript {
    /// Total captured bytes across both directions.
    #[must_use]
    pub fn total_len(&self) -> usize {
        self.client_to_server.len() + self.server_to_client.len()
    }

    /// Zero the server sender's `total_written`, `flist_buildtime` and
    /// `flist_xfertime` stats fields in a PULL's server->client stream.
    ///
    /// The two times are wall-clock milliseconds (upstream: main.c:357-358
    /// handle_stats()), so a loaded host moves them between otherwise
    /// identical runs without changing the stream length. `total_written`
    /// counts every byte `write()` took once multiplexing started, frame
    /// headers included (io.c:977 perform_io(); the handshake goes through
    /// write_buf()'s uncounted safe_write()), so it moves with the MSG_DATA
    /// framing. It is checked against the stream before it is zeroed: it must
    /// equal the multiplexed bytes ahead of the stats' frame.
    ///
    /// The stream is demultiplexed from the end of the unmultiplexed handshake
    /// (the last handshake write is the fixed checksum seed; upstream: compat.c
    /// setup_protocol()). The sender flushes before its stats (upstream:
    /// main.c:1007-1008 `io_flush(FULL_FLUSH); handle_stats()`), so they open
    /// a MSG_DATA frame; after them the data must hold exactly the goodbye
    /// (main.c:933-935 read_final_goodbye(), protocol >= 31) in one of two
    /// layouts: `NDX_DONE` alone, or the echo of the client's `NDX_DEL_STATS`
    /// (rsync.c:336-342) and then `NDX_DONE`. The goodbye may share the stats'
    /// frame: the sender does not flush between them when the client's input
    /// is already buffered (io.c perform_io()).
    /// Anything else is refused rather than guessed at, so a layout change
    /// fails loudly instead of masking the wrong bytes: a zero byte that merely
    /// ends the stats is not a goodbye.
    pub fn mask_pull_stats(&mut self) -> Result<(), TranscriptError> {
        let malformed = |reason: &'static str| TranscriptError::Malformed {
            direction: "server-to-client",
            reason,
        };
        let (mux_start, spans) = self.server_mux()?;
        let mut data = Vec::new();
        let mut frame_starts = Vec::new();
        for (_, start, len) in spans.into_iter().filter(|&(code, _, _)| code == 0) {
            frame_starts.push(data.len());
            data.extend(start..start + len);
        }
        let stream = &self.server_to_client;
        let (at, [_, written, _, build, xfer]) = frame_starts
            .iter()
            .rev()
            .find_map(|&at| {
                let fields = stats_fields(stream, &data, at)?;
                goodbye_follows(stream, &data[fields[4].0 + fields[4].1..]).then_some((at, fields))
            })
            .ok_or_else(|| malformed("stats are not followed by the NDX_DONE goodbye"))?;
        if [build, xfer].iter().any(|&(_, len)| len != VARLONG30_WIDTH) {
            return Err(malformed("flist time field is not a 3-byte varlong30"));
        }
        let framed_before = data[at] - MPLEX_HEADER_LEN - mux_start;
        if varlong30(stream, &data[written.0..written.0 + written.1]) != framed_before as u64 {
            return Err(malformed(
                "total_written is not the multiplexed byte count ahead of the stats",
            ));
        }
        for (start, len) in [written, build, xfer] {
            for &offset in &data[start..start + len] {
                self.server_to_client[offset] = 0;
            }
        }
        Ok(())
    }
}

impl WireTranscript {
    /// Every non-data multiplex frame the server sent, as `(MSG_* code,
    /// payload)` in wire order.
    ///
    /// The stream is demultiplexed from the end of the unmultiplexed handshake,
    /// the fixed checksum seed (upstream: compat.c setup_protocol()); a frame
    /// header is `(MPLEX_BASE + code) << 24 | len` (upstream: io.c:1180
    /// send_msg()).
    ///
    /// # Errors
    ///
    /// [`TranscriptError::Malformed`] when the seed is missing or a frame does
    /// not parse.
    pub fn server_messages(&self) -> Result<Vec<(u8, Vec<u8>)>, TranscriptError> {
        Ok(self
            .server_mux()?
            .1
            .into_iter()
            .filter(|&(code, _, _)| code != 0)
            .map(|(code, start, len)| (code, self.server_to_client[start..start + len].to_vec()))
            .collect())
    }

    /// `(code, payload len)` for every frame the server sent after the
    /// handshake, in order: the frame layout without the payloads.
    ///
    /// # Errors
    ///
    /// [`TranscriptError::Malformed`] when the seed is missing or a frame does
    /// not parse.
    pub fn server_frames(&self) -> Result<Vec<(u8, usize)>, TranscriptError> {
        Ok(self
            .server_mux()?
            .1
            .into_iter()
            .map(|(code, _, len)| (code, len))
            .collect())
    }

    /// Where the server's multiplexing starts and every frame after it.
    fn server_mux(&self) -> Result<(usize, Vec<FrameSpan>), TranscriptError> {
        let stream = &self.server_to_client;
        let malformed = |reason: &'static str| TranscriptError::Malformed {
            direction: "server-to-client",
            reason,
        };
        let start = seed_end(stream).ok_or_else(|| malformed("fixed checksum seed not found"))?;
        Ok((start, frame_spans(stream, start).map_err(malformed)?))
    }

    /// Both directions with the MSG_DATA framing removed, for comparing two
    /// runs whose payloads and message order must match.
    ///
    /// A sender flushes its output only when it is about to block on input
    /// (upstream: io.c perform_io()), so where one MSG_DATA frame ends and the
    /// next begins depends on when the peer's bytes arrive. rsync 3.5.2 shows
    /// the same variance against one fixture. The receiver reads MSG_DATA
    /// payloads as one byte stream (io.c read_buf()), so a split carries no
    /// meaning; [`CanonicalStream`] keeps everything else verbatim.
    ///
    /// The server's multiplexing starts after the fixed checksum seed
    /// (compat.c setup_protocol()). The client's handshake has no such anchor:
    /// it is a protocol int and the negotiation strings over a remote shell
    /// (compat.c negotiate_the_strings()), the greeting, module and argument
    /// lines first on a daemon socket (clientserver.c start_inband_exchange()),
    /// and a client receiver without INC_RECURSE never multiplexes its output
    /// (main.c client_run(), `need_messages_from_generator`). Its multiplexing
    /// is taken to start at the first offset from which frames parse exactly
    /// to the end; the handshake before it is kept verbatim, so that choice
    /// never makes two different streams compare equal.
    ///
    /// # Errors
    ///
    /// [`TranscriptError::Malformed`] when the server stream has no seed or a
    /// server frame does not parse.
    pub fn canonical(&self) -> Result<CanonicalTranscript, TranscriptError> {
        let client = &self.client_to_server;
        let (client_start, client_spans) = (0..=client.len())
            .find_map(|start| frame_spans(client, start).ok().map(|spans| (start, spans)))
            .unwrap_or((client.len(), Vec::new()));
        let (server_start, server_spans) = self.server_mux()?;
        Ok(CanonicalTranscript {
            client_to_server: CanonicalStream::new(client, client_start, &client_spans),
            server_to_client: CanonicalStream::new(
                &self.server_to_client,
                server_start,
                &server_spans,
            ),
        })
    }
}

/// `(MSG_* code, payload start, payload len)` of one multiplex frame.
type FrameSpan = (u8, usize, usize);

/// Offset just past the first occurrence of the fixed checksum seed, the
/// server's last unmultiplexed handshake write (upstream: compat.c
/// setup_protocol()).
fn seed_end(stream: &[u8]) -> Option<usize> {
    let seed = FIXED_CHECKSUM_SEED.to_le_bytes();
    stream
        .windows(seed.len())
        .position(|w| w == seed)
        .map(|at| at + seed.len())
}

/// Every frame from `start` to the end of `stream`; a frame header is
/// `(MPLEX_BASE + code) << 24 | len`, little-endian (upstream: io.c:1180
/// send_msg()). Refuses anything that does not end exactly at the end.
fn frame_spans(stream: &[u8], start: usize) -> Result<Vec<FrameSpan>, &'static str> {
    let mut frames = Vec::new();
    let mut pos = start;
    while pos < stream.len() {
        let header: [u8; 4] = stream
            .get(pos..pos + MPLEX_HEADER_LEN)
            .and_then(|h| h.try_into().ok())
            .ok_or("truncated multiplex header")?;
        let header = u32::from_le_bytes(header);
        let tag = (header >> 24) as u8;
        let len = (header & 0x00ff_ffff) as usize;
        if tag < MPLEX_BASE {
            return Err("multiplex tag below MPLEX_BASE");
        }
        pos += MPLEX_HEADER_LEN;
        if pos + len > stream.len() {
            return Err("multiplex frame runs past end of stream");
        }
        frames.push((tag - MPLEX_BASE, pos, len));
        pos += len;
    }
    Ok(frames)
}

/// One direction of a transfer with its MSG_DATA frame boundaries removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalStream {
    /// The unmultiplexed bytes before the first frame, verbatim.
    pub handshake: Vec<u8>,
    /// `(MSG_* code, payload)` in wire order; each run of adjacent MSG_DATA
    /// frames is one entry, and empty MSG_DATA payloads are dropped.
    pub messages: Vec<(u8, Vec<u8>)>,
}

impl CanonicalStream {
    fn new(stream: &[u8], mux_start: usize, spans: &[FrameSpan]) -> Self {
        let mut messages: Vec<(u8, Vec<u8>)> = Vec::new();
        for &(code, start, len) in spans {
            let payload = &stream[start..start + len];
            match messages.last_mut() {
                Some((0, data)) if code == 0 => data.extend_from_slice(payload),
                _ if code == 0 && payload.is_empty() => {}
                _ => messages.push((code, payload.to_vec())),
            }
        }
        Self {
            handshake: stream[..mux_start].to_vec(),
            messages,
        }
    }
}

/// Panics naming the direction when `left` and `right` differ in more than
/// their MSG_DATA framing (see [`WireTranscript::canonical`]).
#[track_caller]
pub fn assert_same_wire(left: &WireTranscript, right: &WireTranscript, what: &str) {
    let canonical = |t: &WireTranscript| t.canonical().unwrap_or_else(|e| panic!("{what}: {e}"));
    let (l, r) = (canonical(left), canonical(right));
    assert!(
        l.client_to_server == r.client_to_server,
        "{what}: client->server streams differ ({} vs {} bytes)",
        left.client_to_server.len(),
        right.client_to_server.len()
    );
    assert!(
        l.server_to_client == r.server_to_client,
        "{what}: server->client streams differ ({} vs {} bytes)",
        left.server_to_client.len(),
        right.server_to_client.len()
    );
}

/// Both directions of a transfer in [`CanonicalStream`] form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalTranscript {
    /// The client-to-server direction.
    pub client_to_server: CanonicalStream,
    /// The server-to-client direction.
    pub server_to_client: CanonicalStream,
}

/// The five stats fields starting at `data[at]`, as `(index into data, len)`
/// pairs, or `None` when they run past the data.
///
/// Each is a `write_varlong30(f, x, 3)` (upstream: main.c:353-358
/// handle_stats()): three bytes plus one per leading one bit of the first
/// (io.c read_varlong(), `int_byte_extra`).
fn stats_fields(stream: &[u8], data: &[usize], at: usize) -> Option<[(usize, usize); 5]> {
    let mut fields = [(0, 0); 5];
    let mut pos = at;
    for field in &mut fields {
        let len = VARLONG30_WIDTH + stream[*data.get(pos)?].leading_ones() as usize;
        if pos + len > data.len() {
            return None;
        }
        *field = (pos, len);
        pos += len;
    }
    Some(fields)
}

/// The value of a `write_varlong30()` field whose bytes sit at `offsets`
/// (upstream: io.c read_varlong()): the bytes after the first are the low
/// bytes, little-endian, and the first holds the top bits below its
/// extra-byte flags.
fn varlong30(stream: &[u8], offsets: &[usize]) -> u64 {
    let extra = offsets.len() - VARLONG30_WIDTH;
    let head = stream[offsets[0]] & (0xFF >> extra);
    offsets[1..]
        .iter()
        .rev()
        .fold(u64::from(head), |value, &at| {
            value << 8 | u64::from(stream[at])
        })
}

/// Whether `rest` is exactly the sender's goodbye after its stats: a lone
/// `NDX_DONE`, or its echo of `NDX_DEL_STATS` and then `NDX_DONE`
/// (upstream: rsync.c:336-342 read_final_goodbye()).
///
/// The echo is a negative NDX (`0xFF` and a one-byte diff; io.c write_ndx())
/// and five varints (main.c:229-242 write_del_stats()), each one byte plus one
/// per leading one bit of the first (io.c write_varint()).
fn goodbye_follows(stream: &[u8], rest: &[usize]) -> bool {
    let byte = |i: usize| stream[rest[i]];
    let Some((&last, echo)) = rest.split_last() else {
        return false;
    };
    if stream[last] != 0 {
        return false;
    }
    if echo.is_empty() {
        return true;
    }
    if echo.len() < 2 || byte(0) != 0xFF || byte(1) >= 0xFE {
        return false;
    }
    let mut at = 2;
    for _ in 0..5 {
        if at >= echo.len() {
            return false;
        }
        at += 1 + byte(at).leading_ones() as usize;
    }
    at == echo.len()
}

/// Error reading back a capture: the instrument itself failed.
#[derive(Debug)]
pub enum TranscriptError {
    /// A capture file could not be read at all - the trampoline never ran or
    /// never created its sink.
    Missing {
        /// Which direction's file is affected.
        direction: &'static str,
        /// The capture file path.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// A capture file exists but holds zero bytes. A real rsync session
    /// moves bytes in BOTH directions, so an empty capture means the
    /// instrument saw nothing - comparing two empty captures would be a
    /// vacuous pass.
    Empty {
        /// Which direction's file is affected.
        direction: &'static str,
        /// The capture file path.
        path: PathBuf,
    },
    /// A capture does not have the wire layout a normalization step
    /// requires, so it refuses to mask bytes it cannot identify.
    Malformed {
        /// Which direction's stream is affected.
        direction: &'static str,
        /// What the layout check found.
        reason: &'static str,
    },
}

impl std::fmt::Display for TranscriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TranscriptError::Missing {
                direction,
                path,
                source,
            } => write!(
                f,
                "{direction} capture unreadable at {}: {source}",
                path.display()
            ),
            TranscriptError::Empty { direction, path } => write!(
                f,
                "{direction} capture at {} is EMPTY - the trampoline forwarded no bytes",
                path.display()
            ),
            TranscriptError::Malformed { direction, reason } => {
                write!(f, "{direction} capture is malformed: {reason}")
            }
        }
    }
}

impl std::error::Error for TranscriptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TranscriptError::Missing { source, .. } => Some(source),
            TranscriptError::Empty { .. } | TranscriptError::Malformed { .. } => None,
        }
    }
}

/// An `oc-rsync` client [`Command`] carrying the module's normalization set,
/// for a transport the caller wires itself (a remote shell or a daemon URL).
///
/// Every variable the module contract lists is pinned or removed; the caller
/// appends its own flags and operands.
#[must_use]
pub fn normalized_client(client: &Path) -> Command {
    let mut cmd = Command::new(client);
    cmd.arg(format!("--checksum-seed={FIXED_CHECKSUM_SEED}"))
        .env("RSYNC_CHECKSUM_LIST", FIXED_CHECKSUM_LIST)
        .env_remove("RSYNC_COMPRESS_LIST")
        .env_remove("RSYNC_RSH")
        .env_remove("RSYNC_PROTECT_ARGS")
        .env_remove("OC_CONSECUTIVE_MATCH")
        .env_remove("OC_RSYNC_LAZY_FLIST")
        .env_remove("OC_RSYNC_PULL_INC_RECURSE");
    cmd
}

/// One capture slot: a pair of capture-file paths plus the command wiring
/// that routes an oc-rsync client's remote shell through `capture-rsh`.
pub struct TranscriptRecorder {
    c2s: PathBuf,
    s2c: PathBuf,
}

impl TranscriptRecorder {
    /// Create a recorder whose capture files live under `dir`.
    ///
    /// `dir` must exist; a fresh recorder (or a fresh directory) per run
    /// keeps two runs from appending into one file.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self {
            c2s: dir.join("client-to-server.bin"),
            s2c: dir.join("server-to-client.bin"),
        }
    }

    /// Build the client [`Command`], pre-wired for capture and normalized
    /// per the module contract above.
    ///
    /// `client` is spawned; `server` is passed as `--rsync-path`, so the
    /// trampoline execs it as the `--server` peer. `capture_rsh` is the
    /// teeing trampoline binary, wired in as `--rsh`; the caller supplies its
    /// path (an integration test of this crate gets it for free from
    /// `env!("CARGO_BIN_EXE_capture-rsh")`, which Cargo builds before the
    /// test runs). The caller appends its own flags and the
    /// `src`/`fakehost:dest` operands, and may override any env var AFTER
    /// this call (later `env` calls win).
    #[must_use]
    pub fn command(&self, client: &Path, server: &Path, capture_rsh: &Path) -> Command {
        let mut cmd = normalized_client(client);
        cmd.arg("--rsh")
            .arg(capture_rsh)
            .arg("--rsync-path")
            .arg(server)
            .env(TRANSCRIPT_C2S_ENV, &self.c2s)
            .env(TRANSCRIPT_S2C_ENV, &self.s2c);
        cmd
    }

    /// Read both captures back, refusing missing or empty evidence.
    pub fn finish(&self) -> Result<WireTranscript, TranscriptError> {
        let read = |direction: &'static str, path: &Path| -> Result<Vec<u8>, TranscriptError> {
            let bytes = fs::read(path).map_err(|source| TranscriptError::Missing {
                direction,
                path: path.to_path_buf(),
                source,
            })?;
            if bytes.is_empty() {
                return Err(TranscriptError::Empty {
                    direction,
                    path: path.to_path_buf(),
                });
            }
            Ok(bytes)
        };
        Ok(WireTranscript {
            client_to_server: read("client-to-server", &self.c2s)?,
            server_to_client: read("server-to-client", &self.s2c)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_refuses_a_missing_capture() {
        // Why: a comparison that silently read two absent files as equal
        // would pass without the instrument ever running.
        let dir = crate::create_tempdir();
        let recorder = TranscriptRecorder::new(dir.path());
        match recorder.finish() {
            Err(TranscriptError::Missing { direction, .. }) => {
                assert_eq!(direction, "client-to-server");
            }
            other => panic!("expected Missing, got {other:?}"),
        }
    }

    #[test]
    fn finish_refuses_an_empty_capture() {
        // Why: an empty pair compares equal trivially; the harness must
        // treat zero forwarded bytes as instrument failure, not evidence.
        let dir = crate::create_tempdir();
        let recorder = TranscriptRecorder::new(dir.path());
        fs::write(dir.path().join("client-to-server.bin"), b"x").expect("write c2s");
        fs::write(dir.path().join("server-to-client.bin"), b"").expect("write s2c");
        match recorder.finish() {
            Err(TranscriptError::Empty { direction, .. }) => {
                assert_eq!(direction, "server-to-client");
            }
            other => panic!("expected Empty, got {other:?}"),
        }
    }

    /// A pull's server->client shape: handshake ending in the fixed seed,
    /// then multiplexed frames. `frames` are `(tag, payload)` pairs.
    fn pull_stream(frames: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = 32u32.to_le_bytes().to_vec();
        out.extend_from_slice(&FIXED_CHECKSUM_SEED.to_le_bytes());
        out.extend(mux(frames));
        out
    }

    /// A push's client->server shape: the protocol int and one negotiation
    /// vstring (compat.c negotiate_the_strings()), then multiplexed frames.
    fn push_stream(frames: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = PUSH_HANDSHAKE.to_vec();
        out.extend(mux(frames));
        out
    }

    const PUSH_HANDSHAKE: &[u8] = b"\x20\0\0\0\x03md5";

    fn mux(frames: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(tag, payload) in frames {
            let header = (u32::from(tag) << 24) | payload.len() as u32;
            out.extend_from_slice(&header.to_le_bytes());
            out.extend_from_slice(payload);
        }
        out
    }

    fn transcript(client: &[(u8, &[u8])], server: &[(u8, &[u8])]) -> WireTranscript {
        WireTranscript {
            client_to_server: push_stream(client),
            server_to_client: pull_stream(server),
        }
    }

    #[test]
    fn canonical_equates_runs_that_differ_only_in_data_frame_splits() {
        // Why: a sender flushes only when about to block on input (io.c
        // perform_io()), so where a MSG_DATA frame ends moves with the peer's
        // timing - rsync 3.5.2 shows it too. Raw bytes differ; the canonical
        // form must not, in either direction.
        let split = transcript(
            &[(7, b"abc"), (7, b"def"), (9, b"info"), (7, b"gh")],
            &[(7, b"x"), (7, b"yz")],
        );
        let joined = transcript(
            &[(7, b"abcdef"), (9, b"info"), (7, b""), (7, b"gh")],
            &[(7, b"xyz")],
        );
        assert_ne!(split, joined);
        assert_eq!(split.canonical().unwrap(), joined.canonical().unwrap());
        assert_same_wire(&split, &joined, "split vs joined");
        let canonical = split.canonical().unwrap();
        assert_eq!(canonical.client_to_server.handshake, PUSH_HANDSHAKE);
        assert_eq!(
            canonical.client_to_server.messages,
            vec![
                (0, b"abcdef".to_vec()),
                (2, b"info".to_vec()),
                (0, b"gh".to_vec())
            ]
        );
    }

    #[test]
    fn canonical_still_sees_payload_handshake_and_message_order_changes() {
        // Why: the gates built on this form must still fail on a real wire
        // change - one payload byte, one handshake byte, or a message moved
        // to the other side of a data byte.
        let base = transcript(&[(7, b"abc"), (9, b"info"), (7, b"def")], &[(7, b"xyz")]);
        let mut payload = base.clone();
        let last = payload.server_to_client.len() - 1;
        payload.server_to_client[last] ^= 1;
        let mut handshake = base.clone();
        handshake.client_to_server[5] ^= 1;
        let moved = transcript(&[(7, b"abcd"), (9, b"info"), (7, b"ef")], &[(7, b"xyz")]);
        for (other, what) in [
            (payload, "payload"),
            (handshake, "handshake"),
            (moved, "order"),
        ] {
            assert_ne!(
                base.canonical().unwrap(),
                other.canonical().unwrap(),
                "{what} change must survive canonicalisation"
            );
        }
    }

    #[test]
    fn canonical_keeps_an_unmultiplexed_client_stream_whole() {
        // Why: a client receiver without INC_RECURSE never multiplexes its
        // output (main.c client_run(), need_messages_from_generator), so the
        // whole stream is compared verbatim.
        let raw = WireTranscript {
            client_to_server: b"\x20\0\0\0raw".to_vec(),
            server_to_client: pull_stream(&[(7, b"x")]),
        };
        let canonical = raw.canonical().unwrap();
        assert_eq!(canonical.client_to_server.handshake, raw.client_to_server);
        assert!(canonical.client_to_server.messages.is_empty());
        let unseeded = WireTranscript {
            server_to_client: vec![0; 8],
            ..raw
        };
        assert!(matches!(
            unseeded.canonical(),
            Err(TranscriptError::Malformed { reason, .. }) if reason.contains("seed")
        ));
    }

    /// Stats payload: total_read, total_written, total_size, then the two
    /// time fields, each a 3-byte varlong30 (`[byte2, byte0, byte1]`).
    /// `written` is the multiplexed byte count ahead of the stats' frame.
    fn stats(written: u8, build_ms: u8, xfer_ms: u8) -> Vec<u8> {
        vec![
            0, 0x8d, 0, 0, written, 0, 0, 0x65, 0x21, 0, build_ms, 0, 0, xfer_ms, 0,
        ]
    }

    /// The masked form of [`stats`]: every field the mask zeroes.
    fn masked_stats() -> Vec<u8> {
        stats(0, 0, 0)
    }

    fn masked(stream: Vec<u8>) -> Result<Vec<u8>, TranscriptError> {
        let mut t = WireTranscript {
            client_to_server: b"c".to_vec(),
            server_to_client: stream,
        };
        t.mask_pull_stats()?;
        Ok(t.server_to_client)
    }

    #[test]
    fn mask_equates_runs_that_differ_only_in_flist_times() {
        // Why: the sender reports wall-clock flist timings, so a loaded CI
        // host produced same-length, different-byte pulls. Masking must
        // remove exactly that variance and nothing else.
        let slow = pull_stream(&[(7, b"flist"), (7, &stats(9, 1, 2)), (7, &[0])]);
        let fast = pull_stream(&[(7, b"flist"), (7, &stats(9, 0, 0)), (7, &[0])]);
        assert_ne!(slow, fast);
        assert_eq!(masked(slow).unwrap(), masked(fast.clone()).unwrap());
        assert_eq!(
            masked(fast).unwrap(),
            pull_stream(&[(7, b"flist"), (7, &masked_stats()), (7, &[0])]),
        );
    }

    #[test]
    fn mask_keeps_the_deterministic_stats_fields() {
        // Why: total_size and friends are real transfer evidence; a mask
        // that also hid them would blind the gate to content changes.
        let base = pull_stream(&[(7, &stats(0, 3, 4)), (7, &[0])]);
        let mut other_size = stats(0, 3, 4);
        other_size[8] ^= 1;
        let moved = pull_stream(&[(7, &other_size), (7, &[0])]);
        assert_ne!(masked(base).unwrap(), masked(moved).unwrap());
    }

    #[test]
    fn mask_follows_data_across_frame_boundaries_and_skips_other_tags() {
        // Why: buffer flushes can split the trailer across MSG_DATA frames,
        // and non-data frames (MSG_INFO here) carry no stats bytes.
        let whole = stats(0, 5, 6);
        let split = pull_stream(&[
            (7, &whole[..11]),
            (7 + 2, b"info"),
            (7, &whole[11..]),
            (7, &[0]),
        ]);
        let masked_split = masked(split).unwrap();
        let expect = pull_stream(&[
            (7, &masked_stats()[..11]),
            (7 + 2, b"info"),
            (7, &masked_stats()[11..]),
            (7, &[0]),
        ]);
        assert_eq!(masked_split, expect);
    }

    /// The sender's `NDX_DEL_STATS` echo: a negative NDX (`0xFF` and a
    /// one-byte diff) and five one-byte varints.
    const DEL_STATS_ECHO: [u8; 7] = [0xFF, 0x02, 1, 0, 0, 0, 0];

    #[test]
    fn mask_skips_the_del_stats_echo_before_the_goodbye() {
        // Why: at protocol 31 the sender echoes NDX_DEL_STATS after its stats
        // (rsync.c:336-342), so the time fields sit before the echo, not
        // before NDX_DONE. Both framings a flush can produce must mask the
        // times and leave the echo intact.
        let mut echo_goodbye = DEL_STATS_ECHO.to_vec();
        echo_goodbye.push(0);
        for frames in [
            vec![(7, stats(0, 1, 2)), (7, echo_goodbye.clone())],
            vec![
                (7, stats(0, 1, 2)),
                (7, DEL_STATS_ECHO.to_vec()),
                (7, vec![0]),
            ],
        ] {
            let zeroed: Vec<(u8, Vec<u8>)> = frames
                .iter()
                .enumerate()
                .map(|(i, (tag, p))| (*tag, if i == 0 { masked_stats() } else { p.clone() }))
                .collect();
            let as_refs = |f: &[(u8, Vec<u8>)]| -> Vec<u8> {
                pull_stream(
                    &f.iter()
                        .map(|(t, p)| (*t, p.as_slice()))
                        .collect::<Vec<_>>(),
                )
            };
            assert_eq!(masked(as_refs(&frames)).unwrap(), as_refs(&zeroed));
        }
    }

    #[test]
    fn mask_accepts_the_goodbye_in_the_stats_frame() {
        // Why: when the client's NDX_DONE is already buffered the sender does
        // not flush between its stats and its goodbye (io.c perform_io()), so
        // both ride one MSG_DATA frame; the frame boundary carries no meaning.
        let shared = |stats: Vec<u8>| {
            let mut frame = stats;
            frame.push(0);
            pull_stream(&[(7, &[0, 0]), (7, &frame)])
        };
        assert_eq!(
            masked(shared(stats(6, 7, 9))).unwrap(),
            shared(masked_stats())
        );
    }

    #[test]
    fn mask_equates_runs_whose_sender_wrote_a_different_frame_count() {
        // Why: total_written counts frame headers (io.c:977), so the same
        // payload split into one more MSG_DATA frame reports 4 more bytes.
        // That is framing, not content: masked and canonical, both runs match.
        let one = pull_stream(&[(7, b"flist"), (7, &stats(9, 1, 2)), (7, &[0])]);
        let two = pull_stream(&[(7, b"fl"), (7, b"ist"), (7, &stats(13, 1, 2)), (7, &[0])]);
        let canonical = |stream: Vec<u8>| {
            WireTranscript {
                client_to_server: PUSH_HANDSHAKE.to_vec(),
                server_to_client: masked(stream).unwrap(),
            }
            .canonical()
            .unwrap()
        };
        assert_eq!(canonical(one), canonical(two));
    }

    #[test]
    fn mask_refuses_a_total_written_that_disagrees_with_the_stream() {
        // Why: zeroing total_written is only sound because the stream fixes
        // its value; a sender that miscounts must fail the gate, not vanish
        // under the mask.
        let miscounted = pull_stream(&[(7, b"flist"), (7, &stats(10, 1, 2)), (7, &[0])]);
        assert!(matches!(
            masked(miscounted),
            Err(TranscriptError::Malformed { reason, .. }) if reason.contains("total_written")
        ));
    }

    #[test]
    fn mask_refuses_a_stream_without_the_goodbye_trailer() {
        // Why: masking by position is only sound when the layout is the
        // one read_final_goodbye() produces; otherwise refuse loudly.
        let no_goodbye = pull_stream(&[(7, &stats(0, 1, 2))]);
        assert!(matches!(
            masked(no_goodbye),
            Err(TranscriptError::Malformed { reason, .. }) if reason.contains("NDX_DONE")
        ));
        let overrun = {
            let mut s = pull_stream(&[(7, &stats(0, 1, 2)), (7, &[0])]);
            s.pop();
            s
        };
        assert!(matches!(
            masked(overrun),
            Err(TranscriptError::Malformed { .. })
        ));
        let unseeded = vec![0u8; 32];
        assert!(matches!(
            masked(unseeded),
            Err(TranscriptError::Malformed { reason, .. }) if reason.contains("seed")
        ));
    }

    #[test]
    fn finish_returns_both_directions_verbatim() {
        let dir = crate::create_tempdir();
        let recorder = TranscriptRecorder::new(dir.path());
        fs::write(dir.path().join("client-to-server.bin"), b"ping").expect("write c2s");
        fs::write(dir.path().join("server-to-client.bin"), b"pong!").expect("write s2c");
        let transcript = recorder.finish().expect("both present and non-empty");
        assert_eq!(transcript.client_to_server, b"ping");
        assert_eq!(transcript.server_to_client, b"pong!");
        assert_eq!(transcript.total_len(), 9);
    }
}
