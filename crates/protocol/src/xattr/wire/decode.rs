//! Wire protocol decoding for extended attributes.
//!
//! Implements the receive-side functions for xattr data exchange between
//! rsync peers, including full-value and abbreviated (checksum-only)
//! reception.
//!
//! # Upstream Reference
//!
//! - `xattrs.c` - `recv_xattr_request()`, `receive_xattr()`

use std::io::{self, Read};

use crate::max_alloc::effective_max_alloc;
use crate::varint::{read_varint, read_varint_bounded};
use crate::xattr::{
    MAX_FULL_DATUM, MAX_WIRE_XATTR_COUNT, MAX_WIRE_XATTR_NAME_LEN, MAX_XATTR_DIGEST_LEN,
    XattrEntry, XattrList, XattrState,
};

use super::encode::compute_xattr_checksum;
use super::types::{RecvXattrResult, XattrDefinition, XattrSet};

/// Reads a set of xattr name-value definitions from the wire.
///
/// Parses the literal xattr data block that follows an `ndx == 0` indicator
/// during file list transfer. Reads a count of entries, then for each entry
/// reads name length, datum length, name bytes (with NUL terminator), and
/// either the full value or a checksum for abbreviated entries.
///
/// Names are returned in wire format without translation. The caller is
/// responsible for applying `wire_to_local()` if needed.
///
/// # Wire Format
///
/// ```text
/// count      : varint  // number of xattr entries
/// For each entry:
///   name_len  : varint  // includes trailing NUL byte
///   datum_len : varint  // original value length on sender
///   name      : bytes[name_len]  // NUL-terminated
///   If datum_len > MAX_FULL_DATUM (32):
///     checksum : bytes[MAX_XATTR_DIGEST_LEN]  // 16-byte MD5 digest
///   Else:
///     value    : bytes[datum_len]
/// ```
///
/// # Errors
///
/// Returns an error if the stream is truncated, the count is negative,
/// a name is empty, or a name is missing its trailing NUL terminator.
///
/// # Upstream Reference
///
/// See `xattrs.c:receive_xattr()` lines 826-915 - the entry-reading loop
/// after `ndx == 0` and before `rsync_xal_store()`.
///
/// Deviation from upstream: values are bounded by `--max-alloc` only, not by
/// `MAX_XATTR_VALUE_BYTES` / `MAX_XATTR_LIST_BYTES` (`xattrs.c:839-851`), and
/// no namespace filtering or name sorting is done (`xattrs.c:868-918`).
pub fn read_xattr_definitions<R: Read>(reader: &mut R) -> io::Result<XattrSet> {
    // upstream: xattrs.c:826 receive_xattr() reads the count via
    // read_varint_bounded(f, 0, MAX_WIRE_XATTR_COUNT, ...) (io.c:2112-2121),
    // which aborts with exit_cleanup(RERR_PROTOCOL) (exit 2) on a negative or
    // over-range value. Tag both rejections so the core exit-code mapper yields
    // RERR_PROTOCOL, not the RERR_STREAMIO (12) that a bare InvalidData maps to.
    let count =
        read_varint_bounded(reader, 0, MAX_WIRE_XATTR_COUNT as i32, "xattr count")? as usize;

    let mut entries = Vec::with_capacity(count);

    for _ in 0..count {
        // upstream: name_len = read_varint_size(f, MAX_WIRE_XATTR_NAMELEN, ...);
        // datum_len = read_varint_size(f, MAX_WIRE_XATTR_DATALEN, ...) at
        // xattrs.c:835-836. read_varint_size (io.c:2125-2134) aborts with
        // exit_cleanup(RERR_PROTOCOL) (exit 2) on a negative or over-max value,
        // so tag these to reproduce exit 2 rather than RERR_STREAMIO (12).
        let name_len = read_varint(reader)? as usize;
        let datum_len = read_varint(reader)? as usize;

        if name_len > MAX_WIRE_XATTR_NAME_LEN {
            return Err(crate::protocol_violation::protocol_violation(format!(
                "wire size xattr name_len out of range: {name_len} > {MAX_WIRE_XATTR_NAME_LEN}"
            )));
        }
        // upstream: xattrs.c:854 new_array() -> my_alloc() aborts once the
        // datum reaches the negotiated `--max-alloc` (util2.c:75). Bounding by
        // `effective_max_alloc()` accepts a peer that raised `--max-alloc` up to
        // the `0x7fffffff` field ceiling, while a negative varint (which cannot
        // fit the field encoding) still fails this check as RERR_PROTOCOL.
        let max_datum = effective_max_alloc();
        if datum_len > max_datum {
            return Err(crate::protocol_violation::protocol_violation(format!(
                "xattr value length {datum_len} exceeds maximum {max_datum}"
            )));
        }

        let mut name = vec![0u8; name_len];
        reader.read_exact(&mut name)?;

        // upstream: xattrs.c:857-860 receive_xattr() - `name_len < 1 ||
        // name[name_len-1] != '\0'` prints "Invalid xattr name received" and
        // calls exit_cleanup(RERR_FILEIO) (exit 11), a file-IO error, not a
        // protocol (2) or stream (12) error. io::Error::other maps to
        // RERR_FILEIO via the core exit-code mapper's catch-all arm.
        if name.is_empty() || name[name_len - 1] != 0 {
            return Err(io::Error::other("invalid xattr name: missing trailing NUL"));
        }

        name.truncate(name_len - 1);

        let abbreviated = datum_len > MAX_FULL_DATUM;
        let read_len = if abbreviated {
            MAX_XATTR_DIGEST_LEN
        } else {
            datum_len
        };

        let mut datum = vec![0u8; read_len];
        reader.read_exact(&mut datum)?;

        entries.push(XattrDefinition {
            name,
            datum,
            datum_len,
            abbreviated,
        });
    }

    Ok(XattrSet { entries })
}

/// Receives xattr data from the wire during file list transfer.
///
/// Reads the `ndx` varint and dispatches:
/// - Non-negative `ndx` returns [`RecvXattrResult::CacheHit`] with the 0-based cache index.
/// - Negative `ndx` (wire value 0) reads inline literal entries and returns
///   [`RecvXattrResult::Literal`] with the parsed `XattrList`.
///
/// Literal entries with values exceeding [`MAX_FULL_DATUM`] are stored as
/// abbreviated checksums and must be resolved later via the request protocol.
///
/// # Upstream Reference
///
/// See `xattrs.c:receive_xattr()` lines 803-923 - reads `ndx = read_varint(f)`,
/// branches on `ndx != 0` for cache hit vs literal data.
///
/// Deviation from upstream: a name without its trailing NUL is accepted
/// rather than refused with `RERR_FILEIO` (`xattrs.c:857-860`), and the same
/// `read_xattr_definitions` deviations apply.
pub fn recv_xattr<R: Read>(reader: &mut R) -> io::Result<RecvXattrResult> {
    let ndx_plus_one = read_varint(reader)?;
    // upstream: xattrs.c:812-819 reads `int ndx = read_varint(f)` and rejects
    // out-of-range indices with an error. The wire value is an index + 1, so a
    // malicious peer can send i32::MIN, making `ndx_plus_one - 1` underflow and
    // panic under overflow-checks builds. Reject that edge with a protocol
    // error rather than panicking, mirroring upstream's index validation.
    let ndx = ndx_plus_one
        .checked_sub(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid xattr cache index"))?;

    if ndx >= 0 {
        return Ok(RecvXattrResult::CacheHit(ndx as u32));
    }

    // upstream: xattrs.c:826 read_varint_bounded(f, 0, MAX_WIRE_XATTR_COUNT,
    // ...) aborts with exit_cleanup(RERR_PROTOCOL) (exit 2) on an over-range
    // count; tag it so the mapper yields RERR_PROTOCOL, not RERR_STREAMIO (12).
    let count =
        read_varint_bounded(reader, 0, MAX_WIRE_XATTR_COUNT as i32, "xattr count")? as usize;
    let mut list = XattrList::new();

    for _ in 0..count {
        // upstream: name_len/datum_len via read_varint_size (xattrs.c:835-836,
        // io.c:2125-2134) -> exit_cleanup(RERR_PROTOCOL) (exit 2) on overrun.
        let name_len = read_varint(reader)? as usize;
        let datum_len = read_varint(reader)? as usize;

        if name_len > MAX_WIRE_XATTR_NAME_LEN {
            return Err(crate::protocol_violation::protocol_violation(format!(
                "wire size xattr name_len out of range: {name_len} > {MAX_WIRE_XATTR_NAME_LEN}"
            )));
        }
        // upstream: xattrs.c:854 new_array() -> my_alloc() bounds the datum by
        // the negotiated `--max-alloc` (util2.c:75), not by a fixed per-field
        // cap. A negative varint still overruns this check as RERR_PROTOCOL.
        let max_datum = effective_max_alloc();
        if datum_len > max_datum {
            return Err(crate::protocol_violation::protocol_violation(format!(
                "xattr value length {datum_len} exceeds maximum {max_datum}"
            )));
        }

        // upstream: name_len includes a trailing NUL terminator on the wire
        let mut name = vec![0u8; name_len];
        reader.read_exact(&mut name)?;
        if name.last() == Some(&0) {
            name.pop();
        }

        if datum_len > MAX_FULL_DATUM {
            let mut checksum = vec![0u8; MAX_XATTR_DIGEST_LEN];
            reader.read_exact(&mut checksum)?;
            list.push(XattrEntry::abbreviated(name, checksum, datum_len));
        } else {
            let mut value = vec![0u8; datum_len];
            reader.read_exact(&mut value)?;
            list.push(XattrEntry::new(name, value));
        }
    }

    Ok(RecvXattrResult::Literal(list))
}

/// Receives an xattr request and marks entries for sending.
///
/// Called by the sender to process the receiver's request for abbreviated values.
///
/// Wire format uses 1-based numbering. This function converts back to 0-based
/// indices for internal use.
///
/// # Wire Format
///
/// See [`super::encode::send_xattr_request`] for format description.
///
/// Returns the 0-based indices that were requested.
///
/// # Upstream Reference
///
/// See the sender path of `xattrs.c:recv_xattr_request()` (lines 709-777) -
/// accumulates 1-based `num` values from deltas, `num += rel_pos`.
///
/// `fname` is the file-list name of the file the request is for; it only
/// appears in the error text, as upstream's `f_name(file, NULL)` does.
///
/// # Errors
///
/// Returns a protocol violation (`RERR_PROTOCOL`) when:
///
/// - the accumulated `num` overflows `i32` (`xattrs.c:729-735`);
/// - `num` names no entry of `list` (`xattrs.c:762-766`);
/// - the entry it names is not abbreviated on the wire, or was already
///   requested (`xattrs.c:767-771`).
pub fn recv_xattr_request<R: Read>(
    reader: &mut R,
    list: &mut XattrList,
    fname: &str,
) -> io::Result<Vec<usize>> {
    use crate::protocol_violation::protocol_violation;
    let mut indices = Vec::new();
    let mut prior_req = 0i32;

    loop {
        let rel = read_varint(reader)?;
        if rel == 0 {
            // upstream: 0 terminates the request list
            break;
        }

        // upstream: xattrs.c:729-735 rejects signed overflow before
        // `num += rel_pos` (1-based).
        let num = prior_req
            .checked_add(rel)
            .ok_or_else(|| protocol_violation("xattr rel_pos accumulation overflow [sender]"))?;
        // upstream: xattrs.c:762-766 - a num that names no entry, including
        // one below 1 (nums are 1-based), is fatal.
        let idx = num
            .checked_sub(1)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&idx| idx < list.len())
            .ok_or_else(|| {
                protocol_violation(format!("[sender] could not find xattr #{num} for {fname}"))
            })?;
        // upstream: xattrs.c:767-771 - only an item sent abbreviated and
        // still XSTATE_ABBREV may be asked for: one already requested, in
        // this request or an earlier one for any file sharing the list, is
        // fatal. The message names the item by its local name (`rxa->name`).
        let entry = &list.entries()[idx];
        if !entry.should_abbreviate() || entry.state() != XattrState::Abbrev {
            return Err(protocol_violation(format!(
                "[sender] internal abbrev error on {fname} ({}, len={})!",
                String::from_utf8_lossy(entry.local_name()),
                entry.datum_len()
            )));
        }
        list.mark_todo(idx);
        indices.push(idx);
        prior_req = num;
    }

    Ok(indices)
}

/// Receives full values for abbreviated xattr entries from the sender.
///
/// Iterates over the list and for each entry in [`XattrState::Abbrev`](crate::xattr::XattrState::Abbrev)
/// state, reads the value length (varint) and full value bytes from the wire,
/// then updates the entry via [`XattrEntry::set_full_value`]. Entries already
/// in `Done` or `Todo` state are skipped.
///
/// Must be called after [`recv_xattr_request`] has been processed by the sender
/// and the sender has transmitted the requested values via [`send_xattr_values`](super::send_xattr_values).
///
/// # Upstream Reference
///
/// No direct upstream counterpart: upstream's receiver reads values inside
/// `recv_xattr_request()` (`xattrs.c:779-794`), each preceded by its
/// delta-encoded `num` and ended by a zero. This function pairs with
/// `send_xattr_values` and reads length and value only.
pub fn recv_xattr_values<R: Read>(reader: &mut R, list: &mut XattrList) -> io::Result<()> {
    for entry in list.entries_mut() {
        if entry.state().needs_request() {
            // upstream: xattrs.c:780 recv_xattr_request() reads the resolved
            // datum_len via read_varint_size(f_in, MAX_WIRE_XATTR_DATALEN, ...)
            // (io.c:2125-2134) -> exit_cleanup(RERR_PROTOCOL) (exit 2) on overrun.
            let len = read_varint(reader)? as usize;
            // upstream: xattrs.c:788 new_array(rxa->datum_len + name_len) ->
            // my_alloc() bounds the resolved full value by the negotiated
            // `--max-alloc` (util2.c:75). This path allocates `len` bytes up
            // front, so the ceiling is a real allocation bound.
            let max_datum = effective_max_alloc();
            if len > max_datum {
                return Err(crate::protocol_violation::protocol_violation(format!(
                    "xattr value length {len} exceeds maximum {max_datum}"
                )));
            }
            let mut value = vec![0u8; len];
            reader.read_exact(&mut value)?;
            entry.set_full_value(value);
        }
    }
    Ok(())
}

/// Compares an abbreviated xattr checksum against a local value.
///
/// Computes the abbreviation digest of `local_value` (see
/// `compute_xattr_checksum` - the MD5 default of protocol 30-32 is unseeded)
/// and compares it byte-for-byte with `checksum`. Returns `true` if they
/// match, indicating the remote and local xattr values are identical and the
/// full value does not need to be transferred.
///
/// Returns `false` if `checksum` is not exactly [`MAX_XATTR_DIGEST_LEN`] bytes.
///
/// # Upstream Reference
///
/// `xattrs.c:xattr_diff()` (lines 575-647) compares the sender's `datum + 1` abbreviation
/// against the receiver's locally computed digest to decide which values
/// must be requested from the sender.
#[must_use]
pub fn checksum_matches(checksum: &[u8], local_value: &[u8], checksum_seed: i32) -> bool {
    if checksum.len() != MAX_XATTR_DIGEST_LEN {
        return false;
    }
    let local_checksum = compute_xattr_checksum(local_value, checksum_seed);
    checksum == local_checksum
}

#[cfg(test)]
mod edg_panic_tests {
    use super::recv_xattr;
    use std::io;

    /// A malicious peer must not crash the parser by sending a cache index that
    /// underflows the `wire_value - 1` remap. upstream: xattrs.c:812-819 reads
    /// the index and rejects out-of-range values; the varint i32::MIN drives
    /// `ndx_plus_one - 1` past i32::MIN, so the hardened decode must return a
    /// clean InvalidData error rather than panicking under overflow-checks.
    #[test]
    fn recv_xattr_rejects_underflowing_cache_index() {
        // Varint of i32::MIN: leading tag 0xF0 (4 extra bytes) + LE 0x8000_0000.
        let wire = [0xF0u8, 0x00, 0x00, 0x00, 0x80];
        let err = recv_xattr(&mut &wire[..]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
