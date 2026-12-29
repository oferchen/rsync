//! Wire protocol types for the receiver role.
//!
//! Defines the signature header (`SumHead`), sender response attributes
//! (`SenderAttrs`), and the signature block writer used during the
//! request/response exchange between receiver and sender.

use std::io::{self, Read, Write};

use std::num::{NonZeroU8, NonZeroU32};

use engine::signature::FileSignature;
use protocol::codec::NdxCodec;
use protocol::effective_max_alloc;
use protocol::read_varint;
use protocol::wire::MAX_STRONG_SUM_LEN;
use protocol::xattr::{MAX_XATTR_VALUE_BYTES, XattrList};
use signature::SignatureLayout;

use crate::generator::ItemFlags;

/// The longest xname vstring that fits upstream's `MAXPATHLEN` buffer
/// (`rsync.c:414` - `read_vstring(f_in, buf, MAXPATHLEN)`, whose
/// `len >= bufsize` test leaves room for the terminator).
const MAX_XNAME_LEN: usize = 4095;

/// Confines a peer-supplied basis xname to the basedir the receiver joins it to.
///
/// For a basis type (`FNAMECMP_FUZZY` and the alt-dest `FNAMECMP_FUZZY + N`) the
/// xname is a peer-supplied leaf name that the receiver joins to an
/// operator-chosen basedir (`--link-dest` / `--compare-dest` / `--copy-dest`, or
/// the fuzzy dir) and opens as the delta basis. It must never contain a `..` (or
/// a leading `/`) that escapes that dir: a malicious sender could otherwise walk
/// the receiver's filesystem - e.g. `--link-dest=/backup` with an xname of
/// `../../etc/shadow` - and read an out-of-tree file as the basis.
///
/// Upstream sanitizes it ALWAYS, not only in the daemon (`sanitize_paths`) case,
/// because a *client* receiver has `sanitize_paths == 0` and is exactly the
/// victim: `rsync.c:417-434`. The depth budget is 0, so no leading `..`
/// survives.
///
/// Only the basis types use the xname as a path. The other
/// `ITEM_XNAME_FOLLOWS` use - the hard-link `"=> target"` display name - is not
/// a path and is left byte-for-byte.
///
/// # Upstream Reference
///
/// - `rsync.c:431-434` - `if (fnamecmp_type >= FNAMECMP_FUZZY) sanitize_path(buf, buf, "", 0, SP_DEFAULT)`
fn sanitize_basis_xname(fnamecmp_type: Option<protocol::FnameCmpType>, xname: Vec<u8>) -> Vec<u8> {
    if fnamecmp_type.is_some_and(|kind| kind.is_fuzzy()) {
        filters::sanitize_path::sanitize_path_bytes_default(&xname, 0)
    } else {
        xname
    }
}

/// Validates and wraps a sender-echoed basis-type byte.
///
/// Used by [`SenderAttrs::read_with_codec_xattr`] to decode the `fnamecmp_type`.
/// Upstream `rsync.c:409-410` (`read_ndx_and_attrs()`) reads a single byte with
/// `read_byte()`; oc maps it through `FnameCmpType`.
fn parse_fnamecmp_type(byte: u8) -> io::Result<protocol::FnameCmpType> {
    protocol::FnameCmpType::from_wire(byte).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid fnamecmp type: 0x{:02X} {}{}",
                byte,
                crate::role_trailer::error_location!(),
                crate::role_trailer::receiver()
            ),
        )
    })
}

/// Decodes an xname vstring length from its 1- or 2-byte prefix.
///
/// If the high bit of `len_byte` is set the length spans two bytes
/// (`(len_byte & 0x7F) * 256 + second`); otherwise it is `len_byte`. Upstream
/// `io.c:2347-2364` `read_vstring()`.
#[inline]
fn xname_len_from_bytes(len_byte: u8, second: Option<u8>) -> usize {
    if len_byte & 0x80 != 0 {
        ((len_byte & 0x7F) as usize) * 256 + second.unwrap_or(0) as usize
    } else {
        len_byte as usize
    }
}

/// Refuses an xname that does not fit upstream's buffer.
///
/// upstream: io.c:2354-2358 `read_vstring()` prints the line, and rsync.c:414
/// then calls `exit_cleanup(RERR_PROTOCOL)`.
#[inline]
fn check_xname_len(xname_len: usize) -> io::Result<()> {
    if xname_len > MAX_XNAME_LEN {
        return Err(protocol::protocol_violation(format!(
            "over-long vstring received ({xname_len} > {MAX_XNAME_LEN})"
        )));
    }
    Ok(())
}

/// Decides whether the sender-response frame carries xattr abbreviation data.
///
/// Mirrors upstream `receiver.c:987-989`: read when xattrs are preserved and
/// `ITEM_REPORT_XATTR` is set, unless the xattr hardlink optimization elides it
/// for a local-change rename. Upstream also requires `do_xfers`: a
/// `--read-batch` replay, the one caller that can meet the data in a dry run,
/// clears `preserve_xattrs` for it.
#[inline]
fn want_xattr_read(preserve_xattrs: bool, iflags: u16, want_xattr_optim: bool) -> bool {
    preserve_xattrs
        && (iflags & SenderAttrs::ITEM_REPORT_XATTR != 0)
        && !(want_xattr_optim
            && (iflags & SenderAttrs::ITEM_XNAME_FOLLOWS != 0)
            && (iflags & SenderAttrs::ITEM_LOCAL_CHANGE != 0))
}

/// Signature header for delta transfer.
///
/// Represents the header fields of upstream's `struct sum_struct` (`rsync.h`).
/// Contains metadata about the signature blocks that follow.
///
/// # Wire Format
///
/// All fields are transmitted as 32-bit little-endian integers:
/// - `count`: Number of signature blocks
/// - `blength`: Block length in bytes
/// - `s2length`: Strong sum (checksum) length in bytes
/// - `remainder`: Size of the final partial block (0 if file is block-aligned)
///
/// # Upstream Reference
///
/// - `rsync.h:1056-1064` - `struct sum_struct` definition
/// - `io.c:2430` - `write_sum_head()` sends the header
/// - `io.c:2368-2425` - `read_sum_head()` receives the header
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SumHead {
    /// Number of signature blocks.
    pub count: u32,
    /// Block length in bytes.
    pub blength: u32,
    /// Strong sum (checksum) length in bytes.
    pub s2length: u32,
    /// Size of the final partial block (0 if block-aligned).
    pub remainder: u32,
}

impl SumHead {
    /// Creates a new `SumHead` with the specified parameters.
    #[must_use]
    pub const fn new(count: u32, blength: u32, s2length: u32, remainder: u32) -> Self {
        Self {
            count,
            blength,
            s2length,
            remainder,
        }
    }

    /// Creates an empty `SumHead` (no basis file, requests whole-file transfer).
    ///
    /// When count=0, the sender knows to transmit the entire file as literal data.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            count: 0,
            blength: 0,
            s2length: 0,
            remainder: 0,
        }
    }

    /// Computes the total file length described by this sum_head.
    ///
    /// Used in append mode to determine the offset at which to start writing
    /// new data (the sender only sends bytes beyond this length).
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:553-555` - `sum.flength = count * blength; if (remainder) flength -= blength - remainder`
    #[must_use]
    pub const fn flength(&self) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let total = self.count as u64 * self.blength as u64;
        if self.remainder > 0 {
            total - self.blength as u64 + self.remainder as u64
        } else {
            total
        }
    }

    /// The block geometry this head describes, `None` for a whole-file head.
    ///
    /// upstream: receiver.c:611-620 `receive_data()` addresses every
    /// block-match token through the head it read off the wire
    /// (receiver.c:537 `read_sum_head(f_in, &sum)`), never through the
    /// generator's own signature, so the two cannot disagree about a token.
    #[must_use]
    pub(crate) fn layout(&self) -> Option<SignatureLayout> {
        let blength = NonZeroU32::new(self.blength).filter(|_| self.count > 0)?;
        let s2length =
            NonZeroU8::new(u8::try_from(self.s2length).unwrap_or(16)).unwrap_or(NonZeroU8::MIN);
        Some(SignatureLayout::from_raw_parts(
            blength,
            self.remainder,
            u64::from(self.count),
            s2length,
        ))
    }

    /// This head's geometry as a sum-less signature, the shape the delta
    /// applicator resolves block-match tokens through.
    #[must_use]
    pub(crate) fn block_signature(&self) -> Option<FileSignature> {
        self.layout()
            .map(|layout| FileSignature::from_raw_parts(layout, Vec::new(), self.flength()))
    }

    /// Creates a `SumHead` from a file signature.
    #[must_use]
    pub const fn from_signature(signature: &FileSignature) -> Self {
        let layout = signature.layout();
        Self {
            count: layout.block_count() as u32,
            blength: layout.block_length().get(),
            s2length: layout.strong_sum_length().get() as u32,
            remainder: layout.remainder(),
        }
    }

    /// Returns true if this represents a whole-file transfer (no basis).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Writes the sum_head to the wire in rsync format.
    ///
    /// All four fields are written as 32-bit little-endian integers. The
    /// geometry is checked against the same rules the read path applies, so a
    /// header this peer would reject is never one it emits.
    pub fn write<W: Write + ?Sized>(&self, writer: &mut W) -> io::Result<()> {
        protocol::wire::SumHead::with_blocks(
            self.count,
            self.blength,
            self.s2length,
            self.remainder,
        )
        .map_err(Self::malformed)?
        .write(writer)
    }

    /// Decodes and validates a sum_head from its 16-byte little-endian wire
    /// representation.
    ///
    /// The four fields arrive from an authenticated but untrusted peer and size
    /// downstream allocations (`Vec::with_capacity(count)`,
    /// `vec![0u8; s2length]`, per-block `vec![0u8; s2length]`). Without bounds a
    /// malicious sum_head is a memory-exhaustion (DoS) vector, so every field is
    /// range-checked exactly as upstream does before it is used.
    ///
    /// Rejections return an
    /// [`io::ErrorKind::InvalidData`] error, which the receiver already maps to
    /// the `RERR_PROTOCOL` (exit code 2) path for malformed wire input.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:2368-2425` - `read_sum_head()` validates every field and calls
    ///   `exit_cleanup(RERR_PROTOCOL)` on any out-of-range value.
    fn from_wire_bytes(buf: &[u8; 16]) -> io::Result<Self> {
        let head = protocol::wire::SumHead::decode(*buf).map_err(Self::malformed)?;
        Ok(Self {
            count: head.count(),
            blength: head.blength(),
            s2length: head.s2length(),
            remainder: head.remainder(),
        })
    }

    /// Decodes a sum_head against the negotiated protocol and transfer digest,
    /// as the sender's `read_sum_head()` does.
    ///
    /// `blength` is bounded by the protocol's ceiling (`1 << 17` from protocol
    /// 30, `1 << 29` below it). [`from_wire_bytes`](Self::from_wire_bytes)
    /// bounds `s2length` only by the static SHA-1 ceiling; a peer that
    /// negotiated a narrower checksum (XXH64 / XXH3-64 = 8 bytes) could still
    /// advertise a legal-looking 16-byte strong sum, making
    /// [`read_signature_blocks`] consume `4 + s2length` bytes per block while
    /// the generator wrote only `4 + xfer_sum_len`, desyncing the stream.
    /// Gating on the negotiated width closes that gap.
    ///
    /// upstream: io.c:2370 `max_blength = protocol_version < 30 ?
    /// OLD_MAX_BLOCK_SIZE : MAX_BLOCK_SIZE` and io.c:2414-2417 `read_sum_head()` - `if
    /// (sum->s2length > xfer_sum_len) exit_cleanup(RERR_PROTOCOL)`.
    ///
    /// [`read_signature_blocks`]: crate::generator::read_signature_blocks
    fn from_wire_bytes_negotiated(
        buf: &[u8; 16],
        protocol_version: u8,
        xfer_sum_len: u32,
    ) -> io::Result<Self> {
        Self::decode_bounded(*buf, protocol_version, xfer_sum_len)
            .map_err(|detail| protocol::protocol_violation(format!("{detail} [sender]")))
    }

    /// Builds a `RERR_PROTOCOL`-mapped error for a malformed sum_head field.
    ///
    /// upstream: io.c:2368-2425 `read_sum_head()` validates every field and
    /// calls `exit_cleanup(RERR_PROTOCOL)` (exit 2) on any out-of-range value.
    /// The error is tagged so the core exit-code mapper yields RERR_PROTOCOL(2)
    /// rather than RERR_STREAMIO(12), and carries the role trailer upstream
    /// prints via `who_am_i()`.
    fn malformed(detail: protocol::wire::SumHeadError) -> io::Error {
        protocol::protocol_violation(format!("{detail} [receiver]"))
    }

    /// Reads the sum_head a sender echoes ahead of a file's data, held to the
    /// protocol's block-length ceiling and the transfer digest's width.
    ///
    /// upstream: receiver.c:537 `read_sum_head(f_in, &sum)` in the receiver.
    pub(crate) fn read_echoed<R: Read>(
        reader: &mut R,
        protocol_version: u8,
        xfer_sum_len: u32,
    ) -> io::Result<Self> {
        let mut buf = [0u8; 16];
        reader.read_exact(&mut buf)?;
        Self::decode_bounded(buf, protocol_version, xfer_sum_len).map_err(Self::malformed)
    }

    /// Decodes a head under the bounds both ends' `read_sum_head()` applies.
    fn decode_bounded(
        buf: [u8; 16],
        protocol_version: u8,
        xfer_sum_len: u32,
    ) -> Result<Self, protocol::wire::SumHeadError> {
        let head = protocol::wire::SumHead::decode_for_protocol(buf, protocol_version)
            .and_then(|head| head.ensure_s2length_within(xfer_sum_len))?;
        Ok(Self {
            count: head.count(),
            blength: head.blength(),
            s2length: head.s2length(),
            remainder: head.remainder(),
        })
    }

    /// Reads a sum_head from the wire in rsync format.
    pub fn read<R: Read>(reader: &mut R) -> io::Result<Self> {
        let mut buf = [0u8; 16];
        reader.read_exact(&mut buf)?;
        Self::from_wire_bytes(&buf)
    }

    /// The sender's sum_head read: rejects a `blength` past the ceiling of
    /// `protocol_version` and an `s2length` wider than the negotiated transfer
    /// digest width `xfer_sum_len`, tagging the refusal with the sender role.
    ///
    /// The signature-block reader that follows consumes `4 + s2length` bytes
    /// per block, so a header advertising a strong sum wider than the checksum
    /// the generator actually wrote would desync the stream. This is the read
    /// used before [`read_signature_blocks`](crate::generator::read_signature_blocks).
    ///
    /// upstream: io.c:2368 `read_sum_head()`, called from sender.c:358 `receive_sums()`.
    pub fn read_negotiated<R: Read>(
        reader: &mut R,
        protocol_version: u8,
        xfer_sum_len: u32,
    ) -> io::Result<Self> {
        let mut buf = [0u8; 16];
        reader.read_exact(&mut buf)?;
        Self::from_wire_bytes_negotiated(&buf, protocol_version, xfer_sum_len)
    }
}

/// Attributes echoed back by the sender after receiving a file request.
///
/// After the receiver sends NDX + iflags + sum_head, the sender echoes back
/// its own NDX + iflags, potentially with additional fields based on flags.
/// When `ITEM_REPORT_XATTR` is set, xattr abbreviation data follows the
/// standard fields.
///
/// # Upstream Reference
///
/// - `sender.c:483-500` - `write_ndx_and_attrs()` sends these
/// - `rsync.c:328-453` - `read_ndx_and_attrs()` reads them
/// - `xattrs.c:654` - `send_xattr_request()` writes abbreviated xattr values
#[derive(Debug, Clone, Default)]
pub struct SenderAttrs {
    /// Item flags indicating transfer mode.
    pub iflags: u16,
    /// Optional basis file type (if `ITEM_BASIS_TYPE_FOLLOWS` set).
    ///
    /// When present, indicates which basis file the generator selected for
    /// the delta transfer. See `FnameCmpType` for the possible values.
    pub fnamecmp_type: Option<protocol::FnameCmpType>,
    /// Optional alternate basis name (if `ITEM_XNAME_FOLLOWS` set).
    pub xname: Option<Vec<u8>>,
    /// Abbreviated xattr values received from the sender.
    ///
    /// When `ITEM_REPORT_XATTR` is set in iflags, the sender transmits full
    /// values for previously abbreviated xattr entries. Each entry is a
    /// (1-based entry num, value) pair. The receiver uses these to replace
    /// checksum-only entries in the xattr cache.
    ///
    /// # Upstream Reference
    ///
    /// - `xattrs.c:712` - `recv_xattr_request()` reads these on the receiver side
    pub xattr_values: Vec<(i32, Vec<u8>)>,
}

impl SenderAttrs {
    /// Item flag indicating file data will be transferred.
    pub const ITEM_TRANSFER: u16 = 1 << 15; // 0x8000
    /// Item flag indicating basis type follows.
    pub const ITEM_BASIS_TYPE_FOLLOWS: u16 = 1 << 11; // 0x0800
    /// Item flag indicating alternate name follows.
    pub const ITEM_XNAME_FOLLOWS: u16 = 1 << 12; // 0x1000
    /// Item flag indicating xattr data follows.
    pub const ITEM_REPORT_XATTR: u16 = 1 << 8; // 0x0100
    /// Item flag indicating local change (e.g., hardlink with no transfer).
    pub const ITEM_LOCAL_CHANGE: u16 = 1 << 14; // 0x4000
    /// Item flag indicating a newly created destination entry. An `iflags`
    /// that is *exactly* this value, paired with `NDX == cur_flist->used`,
    /// forms the protocol-29 keep-alive frame (`rsync.c:392-397`).
    pub const ITEM_IS_NEW: u16 = 1 << 13; // 0x2000

    /// The item flags to log this row with.
    ///
    /// Below protocol 29 a row carries no item flags, so what changed is
    /// unknown and the itemize columns after the type read `?`.
    ///
    /// upstream: rsync.c:389-390, log.c:1048-1052
    pub(crate) fn log_flags(&self, protocol: protocol::ProtocolVersion) -> ItemFlags {
        let unknown = if protocol.supports_iflags() {
            0
        } else {
            ItemFlags::ITEM_MISSING_DATA
        };
        ItemFlags::from_raw(u32::from(self.iflags) | unknown)
    }

    /// Reads sender attributes from the wire using an NDX codec.
    ///
    /// The sender echoes back NDX + iflags after receiving a file request.
    /// Protocol 30+ uses variable-length delta-encoded NDX values, which
    /// require the codec to maintain state across calls.
    ///
    /// When `preserve_xattrs` is true and the sender sets `ITEM_REPORT_XATTR`,
    /// this also reads abbreviated xattr values from the wire. The
    /// `want_xattr_optim` flag mirrors upstream's `want_xattr_optim`
    /// (`compat.c:783`, set unless the peer advertised `CF_AVOID_XATTR_OPTIM`) -
    /// when active, xattr exchange is skipped for local-change hardlinks.
    ///
    /// # Arguments
    ///
    /// * `reader` - The input stream to read from
    /// * `ndx_codec` - The NDX codec for protocol-aware decoding
    /// * `preserve_xattrs` - Whether xattr preservation is active
    /// * `want_xattr_optim` - Whether xattr hardlink optimization is active
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:2723` - `read_ndx()` for NDX decoding
    /// - `rsync.c:337-390` - `read_ndx_and_attrs()` reads NDX + iflags
    /// - `receiver.c:987-989` - receiver reads xattr data when `ITEM_REPORT_XATTR` set
    /// - `xattrs.c:712` - `recv_xattr_request()` reads abbreviated values
    pub fn read_with_codec<R: Read>(
        reader: &mut R,
        ndx_codec: &mut impl NdxCodec,
    ) -> io::Result<(i32, Self)> {
        Self::read_with_codec_xattr(reader, ndx_codec, false, false)
    }

    /// Reads sender attributes with xattr support.
    ///
    /// See [`read_with_codec`](Self::read_with_codec) for basic usage. This
    /// variant adds xattr abbreviation data reading when the sender includes
    /// `ITEM_REPORT_XATTR` in iflags.
    pub fn read_with_codec_xattr<R: Read>(
        reader: &mut R,
        ndx_codec: &mut impl NdxCodec,
        preserve_xattrs: bool,
        want_xattr_optim: bool,
    ) -> io::Result<(i32, Self)> {
        // Read NDX using protocol-aware codec (handles delta encoding for protocol 30+)
        let ndx = ndx_codec.read_ndx(reader)?;
        let protocol_version = ndx_codec.protocol_version();
        let attrs = Self::read_attrs_after_ndx(
            reader,
            protocol_version,
            preserve_xattrs,
            want_xattr_optim,
        )?;
        Ok((ndx, attrs))
    }

    /// Reads the attribute tail that follows a per-file NDX.
    ///
    /// This is the second half of upstream `read_ndx_and_attrs()`: everything
    /// from the `iflags` read onwards. Splitting it from the NDX read is what
    /// lets `crate::receiver::ndx_stream::read_ndx_and_attrs` honour
    /// `rsync.c:341-342`, where `NDX_DONE` returns *before* any attribute byte
    /// is consumed - calling the combined helper there would swallow two
    /// phantom `iflags` bytes that the peer never sent.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:389-390` - `iflags` via `read_shortint` for protocol >= 29
    /// - `rsync.c:409-410` - basis-type byte on `ITEM_BASIS_TYPE_FOLLOWS`
    /// - `rsync.c:413-415` - xname vstring on `ITEM_XNAME_FOLLOWS`
    /// - `receiver.c:987-989` - xattr data on `ITEM_REPORT_XATTR`
    pub fn read_attrs_after_ndx<R: Read + ?Sized>(
        reader: &mut R,
        protocol_version: u8,
        preserve_xattrs: bool,
        want_xattr_optim: bool,
    ) -> io::Result<Self> {
        let iflags = Self::read_iflags(reader, protocol_version)?;
        let mut attrs = Self::read_names(reader, iflags)?;
        attrs.read_xattr_values(reader, preserve_xattrs, want_xattr_optim)?;
        Ok(attrs)
    }

    /// Reads the item flags, the first field of the attribute tail.
    ///
    /// upstream: rsync.c:389-390
    pub(crate) fn read_iflags<R: Read + ?Sized>(
        reader: &mut R,
        protocol_version: u8,
    ) -> io::Result<u16> {
        // For protocol >= 29, read iflags (shortint = 2 bytes LE)
        Ok(if protocol_version >= 29 {
            let mut iflags_buf = [0u8; 2];
            reader.read_exact(&mut iflags_buf)?;
            u16::from_le_bytes(iflags_buf)
        } else {
            // upstream: rsync.c:390-391 - `ITEM_TRANSFER | ITEM_MISSING_DATA`.
            // ITEM_MISSING_DATA is `1<<16` (rsync.h:266), a log-only bit that
            // does not fit this u16 framing word; `log_flags()` adds it for the
            // log. Upstream likewise masks `iflags &= 0xffff` before the wire
            // (generator.c:670).
            Self::ITEM_TRANSFER
        })
    }

    /// Reads the basis type and the xname that `iflags` announce.
    ///
    /// upstream: rsync.c:409-436
    pub(crate) fn read_names<R: Read + ?Sized>(reader: &mut R, iflags: u16) -> io::Result<Self> {
        let fnamecmp_type = if iflags & Self::ITEM_BASIS_TYPE_FOLLOWS != 0 {
            let mut byte = [0u8; 1];
            reader.read_exact(&mut byte)?;
            Some(parse_fnamecmp_type(byte[0])?)
        } else {
            None
        };

        let xname = if iflags & Self::ITEM_XNAME_FOLLOWS != 0 {
            // Read vstring: upstream io.c:2347-2364 read_vstring()
            // Format: first byte is length; if bit 7 set, length = (byte & 0x7F) * 256 + next_byte
            let mut len_byte = [0u8; 1];
            reader.read_exact(&mut len_byte)?;
            let xname_len = if len_byte[0] & 0x80 != 0 {
                let mut second_byte = [0u8; 1];
                reader.read_exact(&mut second_byte)?;
                xname_len_from_bytes(len_byte[0], Some(second_byte[0]))
            } else {
                xname_len_from_bytes(len_byte[0], None)
            };
            check_xname_len(xname_len)?;
            if xname_len > 0 {
                let mut xname_buf = vec![0u8; xname_len];
                reader.read_exact(&mut xname_buf)?;
                Some(sanitize_basis_xname(fnamecmp_type, xname_buf))
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            iflags,
            fnamecmp_type,
            xname,
            xattr_values: Vec::new(),
        })
    }

    /// Reads the full xattr values a row carries.
    pub(crate) fn read_xattr_values<R: Read + ?Sized>(
        &mut self,
        reader: &mut R,
        preserve_xattrs: bool,
        want_xattr_optim: bool,
    ) -> io::Result<()> {
        // upstream: receiver.c:987-989 - read xattr data when ITEM_REPORT_XATTR is set:
        // preserve_xattrs && iflags & ITEM_REPORT_XATTR && do_xfers
        // && !(want_xattr_optim && BITS_SET(iflags, ITEM_XNAME_FOLLOWS|ITEM_LOCAL_CHANGE)).
        // `want_xattr_read` checks every term except `do_xfers`.
        if want_xattr_read(preserve_xattrs, self.iflags, want_xattr_optim) {
            self.xattr_values = read_xattr_abbreviation_data(reader)?;
        }
        Ok(())
    }

    /// Reads sender attributes from the wire (legacy method for tests).
    ///
    /// **Deprecated**: Use [`read_with_codec`](Self::read_with_codec) for proper protocol 30+ support.
    /// This method only reads a single byte for NDX, which is incorrect for
    /// protocol 30+ that uses variable-length delta encoding.
    ///
    /// # Arguments
    ///
    /// * `reader` - The input stream to read from
    /// * `protocol_version` - The negotiated protocol version
    #[cfg(test)]
    pub fn read<R: Read>(reader: &mut R, protocol_version: u8) -> io::Result<Self> {
        // Legacy implementation: read single byte for NDX (only valid for tests
        // with protocol < 30 or first NDX where delta=1 fits in one byte)
        let mut ndx_byte = [0u8; 1];
        let n = reader.read(&mut ndx_byte)?;
        if n != 1 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "failed to read NDX byte from sender",
            ));
        }

        // For protocol >= 29, read iflags (shortint = 2 bytes LE)
        let iflags = if protocol_version >= 29 {
            let mut iflags_buf = [0u8; 2];
            reader.read_exact(&mut iflags_buf)?;
            u16::from_le_bytes(iflags_buf)
        } else {
            // upstream: rsync.c:390-391 - `ITEM_TRANSFER | ITEM_MISSING_DATA`.
            // ITEM_MISSING_DATA is `1<<16` (rsync.h:266), a log-only bit that
            // does not fit this u16 framing word; `log_flags()` adds it for the
            // log. Upstream likewise masks `iflags &= 0xffff` before the wire
            // (generator.c:670).
            Self::ITEM_TRANSFER
        };

        // Read optional fields based on iflags
        let fnamecmp_type = if iflags & Self::ITEM_BASIS_TYPE_FOLLOWS != 0 {
            let mut byte = [0u8; 1];
            reader.read_exact(&mut byte)?;
            Some(protocol::FnameCmpType::from_wire(byte[0]).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid fnamecmp type: 0x{:02X}", byte[0]),
                )
            })?)
        } else {
            None
        };

        let xname = if iflags & Self::ITEM_XNAME_FOLLOWS != 0 {
            let mut len_byte = [0u8; 1];
            reader.read_exact(&mut len_byte)?;
            let xname_len = if len_byte[0] & 0x80 != 0 {
                let mut second_byte = [0u8; 1];
                reader.read_exact(&mut second_byte)?;
                ((len_byte[0] & 0x7F) as usize) * 256 + second_byte[0] as usize
            } else {
                len_byte[0] as usize
            };
            const MAX_XNAME_LEN: usize = 4096;
            if xname_len > MAX_XNAME_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("xname length {xname_len} exceeds maximum {MAX_XNAME_LEN}"),
                ));
            }
            if xname_len > 0 {
                let mut xname_buf = vec![0u8; xname_len];
                reader.read_exact(&mut xname_buf)?;
                Some(xname_buf)
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            iflags,
            fnamecmp_type,
            xname,
            xattr_values: Vec::new(),
        })
    }
}

/// Writes signature blocks to the wire.
///
/// After writing sum_head, this sends each block's rolling sum and strong sum.
///
/// # Upstream Reference
///
/// - `generator.c:904-905` - `generate_and_send_sums()` writes `sum1` + `sum2`
///   per block
pub fn write_signature_blocks<W: Write + ?Sized>(
    writer: &mut W,
    signature: &FileSignature,
    s2length: u32,
) -> io::Result<()> {
    // upstream: io.c:2414 - a sum_head never advertises more than the widest
    // transfer digest, so a larger width is a caller bug, not something to clamp.
    if s2length > MAX_STRONG_SUM_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("strong sum length {s2length} exceeds {MAX_STRONG_SUM_LEN}"),
        ));
    }
    let s2len = s2length as usize;
    let entry_len = 4 + s2len;
    let mut entry_buf = [0u8; 4 + MAX_STRONG_SUM_LEN as usize];
    for block in signature.blocks() {
        entry_buf[..4].copy_from_slice(&(block.rolling().value() as i32).to_le_bytes());
        entry_buf[4..entry_len].fill(0);
        let strong_bytes = block.strong();
        let copy_len = strong_bytes.len().min(s2len);
        entry_buf[4..4 + copy_len].copy_from_slice(&strong_bytes[..copy_len]);
        writer.write_all(&entry_buf[..entry_len])?;
    }
    Ok(())
}

/// Reads abbreviated xattr values from the sender.
///
/// The sender transmits 1-based entry numbers (delta-encoded) followed by
/// full value data for each entry. A zero terminates the list.
///
/// Returns `(num, value)` pairs where `num` is the 1-based entry number
/// from the original xattr list.
///
/// # Wire Format
///
/// ```text
/// For each entry:
///   relative_num : varint  // num - prior_req (1-based, delta-encoded)
///   length       : varint  // value byte count
///   value        : bytes[length]
/// terminator     : varint  // 0 signals end of list
/// ```
///
/// # Upstream Reference
///
/// - `xattrs.c:712-801` - `recv_xattr_request()` called by receiver (!am_sender)
fn read_xattr_abbreviation_data<R: Read + ?Sized>(
    reader: &mut R,
) -> io::Result<Vec<(i32, Vec<u8>)>> {
    let mut values = Vec::new();
    let mut prior_req = 0i32;

    loop {
        let rel_pos = read_varint(reader)?;
        if rel_pos == 0 {
            break;
        }
        let num = accumulate_xattr_num(prior_req, rel_pos)?;
        prior_req = num;

        let raw_len = read_varint(reader)?;
        let datum_len = check_xattr_datum_len(raw_len)?;
        let mut value = vec![0u8; datum_len];
        reader.read_exact(&mut value)?;

        values.push((num, value));
    }

    Ok(values)
}

/// Accumulates the 1-based xattr entry number, rejecting signed overflow.
///
/// Upstream `xattrs.c:733-737`
/// rejects overflow before `num += rel_pos` to stop a hostile peer wrapping
/// `num` to an arbitrary value.
#[inline]
fn accumulate_xattr_num(prior_req: i32, rel_pos: i32) -> io::Result<i32> {
    prior_req.checked_add(rel_pos).ok_or_else(|| {
        protocol::protocol_violation("xattr rel_pos accumulation overflow [receiver]")
    })
}

/// Validates a raw xattr datum length against the negotiated `--max-alloc`.
///
/// Upstream `xattrs.c:783` reads `datum_len` via
/// `read_varint_size(..., MAX_WIRE_XATTR_DATALEN, ...)` and then allocates it
/// with `new_array()`, whose `my_alloc()` aborts once the request reaches the
/// negotiated `--max-alloc` (util2.c:75). We mirror that by bounding against
/// [`effective_max_alloc`], which defaults to the upstream 1 GiB
/// `DEFAULT_MAX_ALLOC` and rises when the peer raised `--max-alloc` (up to the
/// `0x7fffffff` field ceiling), so a corrupt or hostile frame surfaces as a
/// typed error instead of an unbounded allocation or a varint overflow panic.
#[inline]
fn check_xattr_datum_len(raw_len: i32) -> io::Result<usize> {
    // upstream: xattrs.c:784-787 additionally rejects any single value
    // above MAX_XATTR_VALUE_BYTES with exit_cleanup(RERR_PROTOCOL). That
    // ceiling is hard: unlike the --max-alloc guard it does not rise when the
    // peer raises --max-alloc, so take whichever bound is tighter.
    let max_datum = effective_max_alloc().min(MAX_XATTR_VALUE_BYTES);
    if raw_len < 0 {
        // upstream: io.c:2263-2266 read_varint_size(), whose bound here is
        // MAX_WIRE_XATTR_DATALEN (0x7fffffff).
        return Err(protocol::protocol_violation(format!(
            "wire size xattr datum_len out of range: {raw_len} > {} [receiver]",
            i32::MAX
        )));
    }
    if raw_len as usize > MAX_XATTR_VALUE_BYTES {
        return Err(protocol::protocol_violation(
            "xattr datum_len exceeds per-value limit [receiver]",
        ));
    }
    if raw_len as usize > max_datum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "xattr datum_len {raw_len} exceeds maximum {max_datum} {}{}",
                crate::role_trailer::error_location!(),
                crate::role_trailer::receiver()
            ),
        ));
    }
    Ok(raw_len as usize)
}

/// Writes the generator-side xattr abbreviation request.
///
/// The generator sends 1-based entry numbers (delta-encoded) for the
/// abbreviated xattr values it needs. No value data is included - only the
/// entry numbers. A zero terminates the list.
///
/// # Wire Format
///
/// ```text
/// For each needed entry:
///   relative_num : varint  // num - prior_req (1-based, delta-encoded)
/// terminator     : varint  // 0 signals end of list
/// ```
///
/// # Upstream Reference
///
/// - `xattrs.c:654-706` - `send_xattr_request()` called by generator (fname=NULL)
pub fn write_xattr_request<W: Write + ?Sized>(
    writer: &mut W,
    xattr_list: &XattrList,
) -> io::Result<()> {
    use protocol::write_varint;
    use protocol::xattr::{MAX_FULL_DATUM, XattrState};

    let mut prior_req = 0i32;

    for entry in xattr_list.iter() {
        if entry.datum_len() <= MAX_FULL_DATUM {
            continue;
        }
        match entry.state() {
            // upstream: XSTATE_ABBREV entries matched sender's checksum - skip
            XattrState::Abbrev => continue,
            // upstream: XSTATE_TODO entries need full data from sender
            XattrState::Todo => {}
            // upstream: default - skip
            XattrState::Done => continue,
        }

        let num = entry.num() as i32;
        write_varint(writer, num - prior_req)?;
        prior_req = num;
    }

    // upstream: write_byte(f_out, 0) - terminate the request list
    write_varint(writer, 0)?;

    Ok(())
}

#[cfg(test)]
mod xattr_abbrev_guard_tests {
    //! Defensive-bounds regression tests for `read_xattr_abbreviation_data`.
    //!
    //! These cover the upstream hardening at `xattrs.c:733-737` (signed
    //! rel_pos overflow) and `xattrs.c:783` (bounded `datum_len`). When the
    //! sender wire is misaligned or an attacker injects a hostile frame at
    //! the xattr-abbreviation offset, we want a typed `InvalidData` error
    //! instead of an unbounded allocation or a varint overflow panic.
    use std::io::Write;
    use std::io::{Cursor, ErrorKind};

    use protocol::write_varint;

    use super::read_xattr_abbreviation_data;

    fn encode_varint(value: i32) -> Vec<u8> {
        let mut buf = Vec::new();
        write_varint(&mut buf, value).expect("write_varint");
        buf
    }

    #[test]
    fn rel_pos_overflow_returns_typed_error() {
        // First rel_pos lifts num to near i32::MAX with a zero-length value,
        // then the second rel_pos would overflow the signed accumulator.
        // Mirrors upstream xattrs.c:733-737.
        let mut bytes = Vec::new();
        bytes.extend(encode_varint(i32::MAX - 1));
        bytes.extend(encode_varint(0));
        bytes.extend(encode_varint(2));

        let mut reader = Cursor::new(bytes);
        let err = read_xattr_abbreviation_data(&mut reader).expect_err("must error");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("accumulation overflow"));
    }

    /// The largest number and the largest length are valid: only a step past the
    /// number and a byte past the length are refused (xattrs.c:736, :784).
    #[test]
    fn the_largest_xattr_number_and_length_are_accepted() {
        use protocol::xattr::MAX_XATTR_VALUE_BYTES;

        let mut bytes = Vec::new();
        bytes.extend(encode_varint(1));
        bytes.extend(encode_varint(2));
        bytes.extend(b"AB");
        bytes.extend(encode_varint(i32::MAX - 1));
        bytes.extend(encode_varint(0));
        bytes.extend(encode_varint(0));
        let values = read_xattr_abbreviation_data(&mut Cursor::new(bytes)).expect("valid list");
        assert_eq!(values, [(1, b"AB".to_vec()), (i32::MAX, Vec::new())]);

        let longest = i32::try_from(MAX_XATTR_VALUE_BYTES).expect("cap fits in i32");
        assert_eq!(
            super::check_xattr_datum_len(longest).expect("valid length"),
            MAX_XATTR_VALUE_BYTES
        );
        assert!(super::check_xattr_datum_len(longest + 1).is_err());
        assert!(super::check_xattr_datum_len(-1).is_err());
    }

    /// A requested value above the hard per-value ceiling must be refused.
    ///
    /// WHY: upstream applies `MAX_XATTR_VALUE_BYTES` here independently of
    /// `--max-alloc`, so the ceiling cannot be lifted by a peer that raised
    /// `--max-alloc`. Declared-only: no payload bytes follow the length, so a
    /// pass proves the refusal happened before the allocation rather than
    /// after reading 128 MiB.
    #[test]
    fn datum_len_above_hard_per_value_cap_is_rejected() {
        use protocol::xattr::MAX_XATTR_VALUE_BYTES;

        let mut bytes = Vec::new();
        bytes.extend(encode_varint(1));
        bytes.extend(encode_varint(
            i32::try_from(MAX_XATTR_VALUE_BYTES + 1).expect("cap fits in i32"),
        ));

        let mut reader = Cursor::new(bytes);
        let err = read_xattr_abbreviation_data(&mut reader)
            .expect_err("a value past the hard cap must be refused");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("datum_len"), "{err}");
    }

    #[test]
    fn malformed_sum_head_is_tagged_protocol_violation() {
        // WHY: upstream io.c:2372-2375 read_sum_head() aborts a negative checksum
        // count with exit_cleanup(RERR_PROTOCOL) (exit 2), not RERR_STREAMIO.
        // The InvalidData error must carry the ProtocolViolation marker so the
        // core exit-code mapper yields 2; otherwise a hostile sum_head collapses
        // into the streamio(12) bucket.
        let mut buf = [0u8; 16];
        buf[0..4].copy_from_slice(&(-1i32).to_le_bytes());
        let mut reader = Cursor::new(buf.to_vec());
        let err = super::SumHead::read(&mut reader).expect_err("negative count must abort");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "malformed sum_head must be tagged RERR_PROTOCOL"
        );
        assert!(
            err.to_string().starts_with("Invalid checksum count -1"),
            "{err}"
        );
    }

    #[test]
    fn datum_len_exceeding_cap_returns_typed_error() {
        // datum_len just above the effective --max-alloc ceiling must be
        // rejected with InvalidData rather than triggering a giant `vec!`
        // allocation. Keys off the effective ceiling (default 1 GiB), not a
        // fixed constant. Mirrors upstream xattrs.c:783 bounded read.
        let mut bytes = Vec::new();
        bytes.extend(encode_varint(1));
        bytes.extend(encode_varint((protocol::effective_max_alloc() as i32) + 1));

        let mut reader = Cursor::new(bytes);
        let err = read_xattr_abbreviation_data(&mut reader).expect_err("must error");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("datum_len"));
    }

    #[test]
    fn lowered_max_alloc_rejects_sub_gib_datum_len() {
        // With --max-alloc lowered below the 1 GiB default, a datum length the
        // former fixed cap would have accepted is now rejected - proving the
        // bound tracks the effective ceiling. Uses a small ceiling so the
        // rejected length stays tiny (no large allocation).
        let restore = protocol::effective_max_alloc();
        let lowered = 64usize;
        protocol::set_max_alloc(lowered);

        let mut bytes = Vec::new();
        bytes.extend(encode_varint(1)); // rel_pos
        bytes.extend(encode_varint(200)); // datum_len > lowered, < 1 GiB default

        let mut reader = Cursor::new(bytes);
        let result = read_xattr_abbreviation_data(&mut reader);
        protocol::set_max_alloc(restore);

        let err = result.expect_err("datum above lowered cap must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("datum_len"));
    }

    #[test]
    fn raised_max_alloc_accepts_datum_len_above_default() {
        // With --max-alloc raised, a datum length above the 1 GiB default (but
        // within the raised ceiling) passes the length check and proceeds to
        // read the value bytes. We provide only a truncated body, so the decoder
        // fails at the read (UnexpectedEof), NOT at the length check - proving
        // the length itself is accepted. A small raised ceiling keeps the
        // provided body tiny.
        let restore = protocol::effective_max_alloc();
        let raised = 4096usize;
        protocol::set_max_alloc(raised);

        let mut bytes = Vec::new();
        bytes.extend(encode_varint(1)); // rel_pos
        bytes.extend(encode_varint(2048)); // datum_len within raised ceiling
        // Deliberately omit the 2048 value bytes.

        let mut reader = Cursor::new(bytes);
        let result = read_xattr_abbreviation_data(&mut reader);
        protocol::set_max_alloc(restore);

        let err = result.expect_err("truncated body must error after the accepted length");
        assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
        assert!(!err.to_string().contains("datum_len"));
    }

    #[test]
    fn negative_datum_len_returns_typed_error() {
        // A negative varint at the datum_len slot would historically widen
        // into a giant `usize` via `as usize`. Now it returns InvalidData.
        let mut bytes = Vec::new();
        bytes.extend(encode_varint(1));
        bytes.extend(encode_varint(-1));

        let mut reader = Cursor::new(bytes);
        let err = read_xattr_abbreviation_data(&mut reader).expect_err("must error");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("datum_len"));
    }

    #[test]
    fn empty_list_terminator_succeeds() {
        // Positive control: a lone zero terminator yields an empty Vec.
        let mut bytes = Vec::new();
        bytes.extend(encode_varint(0));

        let mut reader = Cursor::new(bytes);
        let values = read_xattr_abbreviation_data(&mut reader).expect("ok");
        assert!(values.is_empty());
    }

    #[test]
    fn single_legal_entry_round_trips() {
        // Positive control: one (num, value) pair with a small datum_len
        // succeeds and parses correctly.
        let mut bytes = Vec::new();
        bytes.extend(encode_varint(3));
        bytes.extend(encode_varint(4));
        bytes.write_all(b"abcd").unwrap();
        bytes.extend(encode_varint(0));

        let mut reader = Cursor::new(bytes);
        let values = read_xattr_abbreviation_data(&mut reader).expect("ok");
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].0, 3);
        assert_eq!(values[0].1, b"abcd");
    }
}

#[cfg(test)]
mod write_signature_blocks_width_tests {
    use super::*;

    /// A width beyond any negotiable digest must be refused, never truncated:
    /// silently clamping would put a shorter sum on the wire than the
    /// sum_head the peer already read announced, desyncing the stream.
    #[test]
    fn oversized_strong_sum_length_is_refused() {
        let layout = engine::SignatureLayout::from_raw_parts(
            std::num::NonZeroU32::new(700).unwrap(),
            0,
            0,
            std::num::NonZeroU8::new(16).unwrap(),
        );
        let signature = FileSignature::from_raw_parts(layout, vec![], 0);
        let mut out = Vec::new();
        let err = write_signature_blocks(&mut out, &signature, MAX_STRONG_SUM_LEN + 1)
            .expect_err("oversized s2length must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(out.is_empty());
    }
}
