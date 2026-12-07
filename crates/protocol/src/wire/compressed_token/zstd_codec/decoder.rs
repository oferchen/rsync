//! Zstd token decoder for the compressed token wire format.
//!
//! Implements the zstd-specific decoder used by CPRES_ZSTD mode. Maintains a
//! single persistent decompression context across the entire transfer session,
//! processing one DEFLATED_DATA block at a time.
//!
//! - upstream: token.c:recv_zstd_token() lines 839-924

use std::io::{self, Read};

use zstd::zstd_safe::{DCtx, InBuffer, OutBuffer};

#[cfg(feature = "tokio-transfer")]
use super::super::step::drive_async;
use super::super::step::{DeflateSink, TokenDecodeCore, drive_sync};
use super::super::{CompressedToken, MAX_DATA_COUNT, codec_failure};

/// Length of a zstd frame magic number.
const MAGIC_LEN: usize = 4;

/// Wire bytes of the zstd v0.1 to v0.4 legacy frame magics.
///
/// The libzstd that distributions link rsync 3.5.2 against is built with
/// `ZSTD_LEGACY_SUPPORT=5` and answers all four with "unknown frame
/// descriptor". The bundled library is built with `ZSTD_LEGACY_SUPPORT=1`: it
/// decodes v0.4 and reports v0.1 to v0.3 under another code, so they are
/// refused here with the distribution's code.
const REFUSED_LEGACY_MAGICS: [[u8; MAGIC_LEN]; 4] = [
    0x1EB5_2FFD_u32.to_le_bytes(),
    0xFD2F_B522_u32.to_le_bytes(),
    0xFD2F_B523_u32.to_le_bytes(),
    0xFD2F_B524_u32.to_le_bytes(),
];

/// `-ZSTD_error_prefix_unknown`, the code libzstd returns for a frame whose
/// magic it does not know.
const PREFIX_UNKNOWN: i32 = -10;

/// Zstd decoder state for receiving compressed tokens.
///
/// Maintains a single persistent `ZSTD_DCtx` across the **entire transfer
/// session** (all files). Upstream rsync never resets the decompression
/// context between files - the session is one continuous zstd stream.
///
/// Between files, only the token index (rx_token) resets to 0, matching
/// upstream token.c:866-869 (r_init state just resets rx_token).
///
/// The decoder processes one DEFLATED_DATA block at a time, matching
/// upstream's state machine (r_idle -> r_inflating -> r_idle). Each step
/// decompresses into a fixed `out_buffer_size` buffer and that step's output is
/// emitted as one literal before the next step runs, so memory never depends
/// on the compression ratio. When all compressed input is consumed and the
/// output buffer is not full, the decoder returns to idle to read the next
/// wire flag.
///
/// upstream: token.c:recv_zstd_token() - DCtx created once (line 847),
/// never reset between files (lines 866-869 only reset rx_token)
pub(in crate::wire::compressed_token) struct ZstdTokenDecoder {
    /// Shared sans-io decode state machine (framing, run index, output chunking).
    core: TokenDecodeCore,
    /// Algorithm-specific decompression half.
    deflate: ZstdDeflate,
}

/// Zstd decompression sink: the algorithm-specific half of the sans-io decoder.
///
/// Owns the persistent `ZSTD_DCtx` (never reset between files), the scratch
/// output buffer, and the single-block compressed input. The shared
/// [`TokenDecodeCore`] drives all wire framing and delegates one DEFLATED_DATA
/// block at a time here.
///
/// upstream: token.c:recv_zstd_token() - DCtx created once (line 847),
/// never reset between files (lines 866-869 only reset rx_token)
struct ZstdDeflate {
    /// Persistent zstd decompression context.
    decoder: DCtx<'static>,
    /// Scratch buffer for decompression output.
    /// upstream: out_buffer_size = ZSTD_DStreamOutSize() * 2
    output_buf: Vec<u8>,
    /// Reusable buffer for compressed input data read from the wire.
    compressed_input_buf: Vec<u8>,
    /// Bytes of `compressed_input_buf` already fed to the decoder; carried
    /// across steps like upstream's `zstd_in_buff.pos`.
    input_pos: usize,
    /// First bytes of the current zstd frame fed to the decoder so far.
    frame_head: [u8; MAGIC_LEN],
    /// Number of valid bytes in `frame_head`.
    frame_head_len: usize,
}

impl ZstdDeflate {
    /// Extends the recorded frame head with `pending` and reports whether it
    /// now spells a refused legacy magic.
    fn starts_refused_legacy_frame(&self, pending: &[u8]) -> bool {
        let have = self.frame_head_len;
        if have == MAGIC_LEN {
            return false;
        }
        let take = (MAGIC_LEN - have).min(pending.len());
        let mut head = self.frame_head;
        head[have..have + take].copy_from_slice(&pending[..take]);
        have + take == MAGIC_LEN && REFUSED_LEGACY_MAGICS.contains(&head)
    }

    /// Records the `consumed` bytes of `pending` as part of the frame head,
    /// or starts a new frame when the decoder reported the end of one.
    fn track_frame(&mut self, pending_start: usize, consumed: usize, frame_ended: bool) {
        if frame_ended {
            self.frame_head_len = 0;
            return;
        }
        let have = self.frame_head_len;
        let take = (MAGIC_LEN - have).min(consumed);
        self.frame_head[have..have + take]
            .copy_from_slice(&self.compressed_input_buf[pending_start..pending_start + take]);
        self.frame_head_len = have + take;
    }
}

impl DeflateSink for ZstdDeflate {
    fn accumulates(&self) -> bool {
        false
    }

    fn begin_block(&mut self, payload: &[u8]) {
        // upstream: token.c:874-878 - read_buf into cbuf, zstd_in_buff.pos = 0
        self.compressed_input_buf.clear();
        self.compressed_input_buf.extend_from_slice(payload);
        self.input_pos = 0;
    }

    fn push_block(&mut self, payload: &[u8]) -> io::Result<()> {
        // Never called: zstd does not accumulate consecutive blocks.
        self.compressed_input_buf.extend_from_slice(payload);
        Ok(())
    }

    fn decompress_step(&mut self, output: &mut Vec<u8>) -> io::Result<bool> {
        // upstream: token.c:895-919 r_inflating - one ZSTD_decompressStream
        // into the fixed out_buffer_size dbuf; its output is returned before
        // any more input is decompressed.
        let pending_start = self.input_pos;
        if self.starts_refused_legacy_frame(&self.compressed_input_buf[pending_start..]) {
            // upstream: token.c:899-903 with a libzstd built without v0.1 to
            // v0.4 support - ZSTD_decompressStream fails before any output.
            return Err(codec_failure(format!(
                "ZSTD decomp returned {PREFIX_UNKNOWN} (0 bytes)"
            )));
        }
        let mut in_buf = InBuffer::around(&self.compressed_input_buf[pending_start..]);
        let mut out_buf = OutBuffer::around(self.output_buf.as_mut_slice());
        let result = self.decoder.decompress_stream(&mut out_buf, &mut in_buf);
        let produced = out_buf.pos();
        let consumed = in_buf.pos();
        let hint = match result {
            Ok(hint) => hint,
            // upstream: token.c:899-903 - `%d` of the size_t error code prints
            // its low 32 bits as a negative int.
            Err(code) => {
                return Err(codec_failure(format!(
                    "ZSTD decomp returned {} ({produced} bytes)",
                    code as i32
                )));
            }
        };
        // A zero hint means the frame is fully decoded: the next byte starts
        // a new frame.
        self.track_frame(pending_start, consumed, hint == 0);
        self.input_pos += consumed;
        output.extend_from_slice(&self.output_buf[..produced]);
        // upstream: token.c:911-912 - input consumed and output buffer not full
        // means the block is finished; read the next flag.
        Ok(self.input_pos == self.compressed_input_buf.len() && produced < self.output_buf.len())
    }
}
impl ZstdTokenDecoder {
    /// Creates a zstd decoder with a fresh persistent decompression context.
    ///
    /// The `ZSTD_DCtx` lives for the whole transfer session and is never reset
    /// between files; see the type-level documentation.
    pub(in crate::wire::compressed_token) fn new() -> io::Result<Self> {
        // upstream: token.c:847-851 - a fresh DCtx, no parameters.
        let decoder =
            DCtx::try_create().ok_or_else(|| io::Error::other("ZSTD_createDStream failed"))?;
        // upstream: token.c line 854 - out_buffer_size = ZSTD_DStreamOutSize() * 2
        let out_size = DCtx::out_size() * 2;
        Ok(Self {
            core: TokenDecodeCore::new(false),
            deflate: ZstdDeflate {
                decoder,
                output_buf: vec![0u8; out_size],
                compressed_input_buf: Vec::with_capacity(MAX_DATA_COUNT),
                input_pos: 0,
                frame_head: [0; MAGIC_LEN],
                frame_head_len: 0,
            },
        })
    }

    /// Returns whether the decoder has received its first token.
    pub(in crate::wire::compressed_token) fn initialized(&self) -> bool {
        self.core.initialized
    }

    /// Resets decoder state for a new file.
    ///
    /// Only resets the token index and buffering state. The zstd decompression
    /// context is NOT reinitialized - upstream rsync uses a single continuous
    /// stream across all files in the session.
    ///
    /// upstream: token.c:866-869 - r_init only resets rx_token to 0
    pub(in crate::wire::compressed_token) fn reset(&mut self) {
        self.core.reset();
        self.deflate.compressed_input_buf.clear();
        self.deflate.input_pos = 0;
        // Keep initialized=true - the DCtx is still valid from the same stream
    }

    /// Receives the next token from a zstd-compressed stream.
    ///
    /// A thin blocking driver over the shared sans-io decode state machine.
    ///
    /// upstream: token.c:recv_zstd_token() lines 864-923
    pub(in crate::wire::compressed_token) fn recv_token<R: Read>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<CompressedToken> {
        drive_sync(&mut self.core, &mut self.deflate, reader)
    }

    /// Async counterpart to [`recv_token`](Self::recv_token), backed by the same
    /// sans-io state machine.
    #[cfg(feature = "tokio-transfer")]
    pub(in crate::wire::compressed_token) async fn recv_token_async<R>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<CompressedToken>
    where
        R: tokio::io::AsyncRead + Unpin + ?Sized,
    {
        drive_async(&mut self.core, &mut self.deflate, reader).await
    }

    /// Noop for zstd - no dictionary synchronization needed.
    pub(in crate::wire::compressed_token) fn see_token(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }
}
